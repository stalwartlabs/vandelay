/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use smallvec::SmallVec;

use super::{Desired, DisposalMailboxes, Group, Locals};
use crate::archive::LocalId;
use crate::archive::state::export::RetryKind;
use crate::error::Error;
use crate::export::target::{Maps, TargetJson};
use crate::export::{Exporter, UpdateMatched};
use crate::jmap::request::SetRequest;
use crate::sync::TypeCounts;
use crate::types::ObjectType;

const STATE_PROPERTIES: [&str; 3] = ["messageId", "keywords", "mailboxIds"];
const SYSTEM_KEYWORDS: [&str; 5] = ["$seen", "$flagged", "$answered", "$draft", "$forwarded"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TargetRead {
    Keys,
    State,
}

impl TargetRead {
    pub(super) fn properties(self) -> &'static [&'static str] {
        match self {
            TargetRead::Keys => &STATE_PROPERTIES[..1],
            TargetRead::State => &STATE_PROPERTIES,
        }
    }
}

impl From<UpdateMatched> for TargetRead {
    fn from(update: UpdateMatched) -> TargetRead {
        match update {
            UpdateMatched::Keep => TargetRead::Keys,
            UpdateMatched::Keywords => TargetRead::State,
        }
    }
}

pub(super) struct TargetState {
    id: Box<str>,
    keywords: SmallVec<[Box<str>; 4]>,
    mailboxes: SmallVec<[Box<str>; 2]>,
}

impl TargetState {
    pub(super) fn from_target(v: &Value) -> Option<TargetState> {
        let set = |key: &str| {
            v.get(key)
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter(|(_, on)| on.as_bool() == Some(true))
                .map(|(k, _)| k.as_str())
        };
        Some(TargetState {
            id: TargetJson(v).id()?.into(),
            keywords: set("keywords")
                .map(|k| k.to_ascii_lowercase().into_boxed_str())
                .collect(),
            mailboxes: set("mailboxIds").map(Box::from).collect(),
        })
    }
}

pub(super) struct Expressible(HashSet<Box<str>>);

impl Expressible {
    fn of(locals: &Locals) -> Expressible {
        let mut set: HashSet<Box<str>> = SYSTEM_KEYWORDS.into_iter().map(Box::from).collect();
        for local in &locals.0 {
            for keyword in &local.row.keywords {
                if !set.contains(keyword.as_str()) {
                    set.insert(keyword.to_ascii_lowercase().into_boxed_str());
                }
            }
        }
        Expressible(set)
    }

    fn contains(&self, keyword: &str) -> bool {
        self.0.contains(keyword)
    }
}

impl TargetState {
    pub(super) fn patch(
        &self,
        keywords: &Map<String, Value>,
        mailboxes: &[&str],
        expressible: &Expressible,
        images: &HashSet<&str>,
    ) -> Map<String, Value> {
        let mut patch = Map::new();
        for keyword in keywords.keys() {
            if !self
                .keywords
                .iter()
                .any(|t| t.eq_ignore_ascii_case(keyword))
            {
                patch.insert(
                    pointer("keywords", &keyword.to_ascii_lowercase()),
                    Value::Bool(true),
                );
            }
        }
        for keyword in &self.keywords {
            if expressible.contains(keyword)
                && !keywords.keys().any(|k| k.eq_ignore_ascii_case(keyword))
            {
                patch.insert(pointer("keywords", keyword), Value::Null);
            }
        }
        if mailboxes.is_empty() {
            return patch;
        }
        for mailbox in mailboxes {
            if !self.mailboxes.iter().any(|t| **t == **mailbox) {
                patch.insert(pointer("mailboxIds", mailbox), Value::Bool(true));
            }
        }
        for mailbox in &self.mailboxes {
            if images.contains(&**mailbox) && !mailboxes.contains(&&**mailbox) {
                patch.insert(pointer("mailboxIds", mailbox), Value::Null);
            }
        }
        patch
    }
}

fn pointer(prefix: &str, key: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + 1 + key.len());
    out.push_str(prefix);
    out.push('/');
    for ch in key.chars() {
        match ch {
            '~' => out.push_str("~0"),
            '/' => out.push_str("~1"),
            ch => out.push(ch),
        }
    }
    out
}

pub(super) struct Matched<'g, 't> {
    pub(super) group: &'g Group,
    pub(super) target: &'t TargetState,
}

struct Update<'g, 't> {
    group: &'g Group,
    id: &'t str,
    patch: Map<String, Value>,
}

pub(super) struct Patcher<'e, 'a> {
    pub(super) exporter: &'e Exporter<'a>,
    pub(super) maps: &'e Maps,
    pub(super) locals: &'e Locals,
    pub(super) disposal: &'e DisposalMailboxes,
}

impl Patcher<'_, '_> {
    pub(super) fn run(
        &self,
        matched: &[Matched<'_, '_>],
        counts: &mut TypeCounts,
    ) -> Result<usize, Error> {
        let exporter = self.exporter;
        let ty = ObjectType::Email;
        let expressible = Expressible::of(self.locals);
        let images: HashSet<&str> = self
            .maps
            .targets(ObjectType::Mailbox)
            .map(|id| id.0.as_str())
            .collect();
        let mut updates = Vec::new();
        let mut settled: Vec<&Group> = Vec::new();
        let mut mailboxes: SmallVec<[&str; 2]> = SmallVec::new();
        for m in matched {
            let Some(desired) = Desired::of(m.group, self.locals, self.disposal) else {
                counts.skipped += 1;
                continue;
            };
            mailboxes.clear();
            mailboxes.extend(
                desired
                    .mailboxes
                    .iter()
                    .filter_map(|l| self.maps.get(ObjectType::Mailbox, *l))
                    .map(|id| id.0.as_str()),
            );
            let patch = m
                .target
                .patch(&desired.keywords, &mailboxes, &expressible, &images);
            if patch.is_empty() {
                counts.skipped += 1;
                settled.push(m.group);
            } else {
                updates.push(Update {
                    group: m.group,
                    id: &m.target.id,
                    patch,
                });
            }
        }
        if exporter.is_dry_run() {
            counts.updated += updates.len() as u64;
            return Ok(0);
        }
        let limit = usize::try_from(exporter.account.limits().max_objects_in_set.max(1))
            .unwrap_or(usize::MAX);
        let mut failed: Vec<(&Group, String)> = Vec::new();
        let mut failed_total = 0;
        let mut sent: Vec<(&str, &Group)> = Vec::with_capacity(limit.min(updates.len()));
        let mut rest = updates.into_iter();
        loop {
            if !failed.is_empty() || !settled.is_empty() {
                self.record(&failed, &settled)?;
                failed_total += failed.len();
                failed.clear();
                settled.clear();
            }
            if rest.len() == 0 {
                break;
            }
            if !sent.is_empty() {
                exporter.checkpoint()?;
            }
            sent.clear();
            let mut update = Map::new();
            for u in rest.by_ref().take(limit) {
                sent.push((u.id, u.group));
                update.insert(u.id.to_owned(), Value::Object(u.patch));
            }
            let request = SetRequest {
                update: Some(Value::Object(update)),
                ..SetRequest::default()
            };
            let outcome = match exporter.set(ty.jmap_name(), request) {
                Ok(outcome) => outcome,
                Err(e) => {
                    let e = Error::from(e);
                    if e.aborts_run() {
                        return Err(e);
                    }
                    exporter.options.logger.warn(format_args!(
                        "Email/set of {} keyword and mailbox updates failed: {e}",
                        sent.len()
                    ));
                    counts.failed += sent.len() as u64;
                    failed.extend(sent.iter().map(|(_, g)| (*g, e.to_string())));
                    continue;
                }
            };
            let updated: HashSet<&str> = outcome.updated.iter().map(String::as_str).collect();
            let not_updated: HashMap<&str, &Value> = outcome
                .not_updated
                .iter()
                .map(|(id, err)| (id.as_str(), err))
                .collect();
            for (id, group) in &sent {
                if updated.contains(id) {
                    counts.updated += 1;
                    settled.push(group);
                    continue;
                }
                let error = not_updated
                    .get(id)
                    .map_or_else(|| "missing from the response".to_owned(), |e| e.to_string());
                exporter
                    .options
                    .logger
                    .warn(format_args!("Email {id} not updated: {error}"));
                counts.failed += 1;
                failed.push((*group, error));
            }
        }
        Ok(failed_total)
    }

    fn record(&self, failed: &[(&Group, String)], settled: &[&Group]) -> Result<(), Error> {
        let ty = ObjectType::Email;
        let exporter = self.exporter;
        let tx = exporter.store.begin().map_err(Error::partial)?;
        let state = tx.store().export_state(exporter.target);
        for (group, error) in failed {
            for member in group.kept().iter().chain(group.left_out()) {
                state
                    .record_failure(ty, *member, RetryKind::Update, error)
                    .map_err(Error::partial)?;
            }
        }
        let retried: HashSet<LocalId> = state
            .retries(ty)
            .map_err(Error::partial)?
            .into_iter()
            .filter(|retry| retry.kind == RetryKind::Update)
            .map(|retry| retry.local)
            .collect();
        for group in settled {
            for member in group.kept().iter().chain(group.left_out()) {
                if retried.contains(member) {
                    state.clear_retry(ty, *member).map_err(Error::partial)?;
                }
            }
        }
        tx.commit().map_err(Error::partial)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/export/email/patch/tests.rs"]
mod tests;
