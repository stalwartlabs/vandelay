/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod ews;
pub mod gmail;
pub mod graph;
mod raw;
mod wire;
pub mod zimbra;

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write};
use std::mem;

use serde_json::{Map, Value};

use crate::archive::LocalId;
use crate::exchange::address::SmtpAddress;
use crate::import::Keyed;

pub use raw::RawRules;
pub(crate) use wire::indexed;
use wire::{Action, Condition};
pub use wire::{Importance, MessageKind, Sensitivity};

const MAX_ITEMS: usize = 16;
const MAX_VALUES: usize = 64;
const MAX_REDIRECT_ADDRESSES: usize = 16;
const MAX_TEXT: usize = 255;
const MAX_NAME: usize = 255;
const MAX_KEYWORD: usize = 255;
const MAX_KILOBYTES: u64 = 4_294_967_296;
const DEFAULT_REDIRECTS: usize = 1;

#[derive(Debug, Clone, PartialEq)]
pub struct MailRuleRow {
    pub position: i64,
    pub name: Box<str>,
    pub rule: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Converted {
    pub rules: Vec<Keyed<MailRuleRow>>,
    pub losses: Vec<RuleLoss>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleLoss {
    pub rule: Box<str>,
    pub effect: LossEffect,
    pub reason: LossReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LossEffect {
    RuleDropped,
    PartDropped,
    Approximated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LossReason {
    Condition(&'static str),
    Exception(&'static str),
    Action(&'static str),
    UnknownCondition(Box<str>),
    UnknownException(Box<str>),
    UnknownAction(Box<str>),
    RedirectAddress(Box<str>),
    Subdomains,
    QueryTerm(Box<str>),
    FolderMissing(Box<str>),
    Keyword(Box<str>),
    Nested,
    NoActions,
    EmptyValue,
    TooMany { list: &'static str, count: usize },
    TooManyValues(usize),
    ValueTooLong,
    TooManyRedirects { count: usize, limit: usize },
    Server(&'static str),
    Recipient(Box<str>),
    DeletesAfterLoss(Box<LossReason>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleCaps {
    pub redirects: usize,
}

#[derive(Debug, Clone, Default)]
pub struct MailboxIndex {
    folders: HashMap<Box<str>, LocalId>,
    archive: Option<LocalId>,
    missing: Option<LocalId>,
}

impl RuleCaps {
    pub const UNCAPPED: RuleCaps = RuleCaps {
        redirects: usize::MAX,
    };
}

impl Default for RuleCaps {
    fn default() -> RuleCaps {
        RuleCaps {
            redirects: DEFAULT_REDIRECTS,
        }
    }
}

impl MailboxIndex {
    pub fn insert(&mut self, key: impl Into<Box<str>>, local: LocalId) {
        self.folders.insert(key.into(), local);
    }

    pub fn set_archive(&mut self, local: LocalId) {
        self.archive = Some(local);
    }

    fn assume_present(&mut self) {
        self.missing = Some(LocalId::from_raw(0));
    }

    fn get(&self, key: &str) -> Option<LocalId> {
        self.folders.get(key).copied().or(self.missing)
    }

    fn archive(&self) -> Option<LocalId> {
        self.archive.or(self.missing)
    }
}

impl<K: Into<Box<str>>> FromIterator<(K, LocalId)> for MailboxIndex {
    fn from_iter<I: IntoIterator<Item = (K, LocalId)>>(iter: I) -> MailboxIndex {
        MailboxIndex {
            folders: iter
                .into_iter()
                .map(|(key, local)| (key.into(), local))
                .collect(),
            archive: None,
            missing: None,
        }
    }
}

impl fmt::Display for LossEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LossEffect::RuleDropped => "rule not migrated",
            LossEffect::PartDropped => "part of the rule not migrated",
            LossEffect::Approximated => "migrated approximately",
        })
    }
}

impl fmt::Display for LossReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LossReason::Condition(what) => write!(f, "condition {what} has no equivalent"),
            LossReason::Exception(what) => write!(f, "exception {what} has no equivalent"),
            LossReason::Action(what) => write!(f, "action {what} has no equivalent"),
            LossReason::UnknownCondition(what) => write!(f, "condition {what} is not supported"),
            LossReason::UnknownException(what) => write!(f, "exception {what} is not supported"),
            LossReason::UnknownAction(what) => write!(f, "action {what} is not supported"),
            LossReason::RedirectAddress(address) => {
                write!(
                    f,
                    "forwarding address {address} is not a valid email address"
                )
            }
            LossReason::Subdomains => f.write_str("a domain test now also matches its subdomains"),
            LossReason::QueryTerm(term) => write!(f, "search term {term} cannot be converted"),
            LossReason::FolderMissing(folder) => {
                write!(f, "folder {folder} is not in the archive")
            }
            LossReason::Keyword(keyword) => write!(f, "{keyword} became a keyword"),
            LossReason::Nested => f.write_str("nested rules have no equivalent"),
            LossReason::NoActions => f.write_str("no action is left"),
            LossReason::EmptyValue => f.write_str("a condition has no value"),
            LossReason::TooMany { list, count } => {
                write!(f, "{count} {list}, above the limit of {MAX_ITEMS}")
            }
            LossReason::TooManyValues(count) => {
                write!(
                    f,
                    "a condition has {count} values, above the limit of {MAX_VALUES}"
                )
            }
            LossReason::ValueTooLong => {
                write!(f, "a value is longer than {MAX_TEXT} bytes")
            }
            LossReason::TooManyRedirects { count, limit } => write!(
                f,
                "it forwards to {count} addresses, the server allows {limit} per rule"
            ),
            LossReason::Server(what) => f.write_str(what),
            LossReason::Recipient(dn) => {
                write!(f, "recipient {dn} has no email address in the directory")
            }
            LossReason::DeletesAfterLoss(part) => write!(
                f,
                "it deletes the message after an action that cannot be migrated ({part}); without that action the message would be lost"
            ),
        }
    }
}

#[derive(Debug)]
struct Draft {
    origin: Box<str>,
    name: Box<str>,
    position: i64,
    enabled: bool,
    match_all: bool,
    stop: bool,
    conditions: Vec<Condition>,
    exceptions: Vec<Condition>,
    actions: Vec<Action>,
    dropped: Option<LossReason>,
    notes: Vec<(LossEffect, LossReason)>,
}

impl Draft {
    fn new(origin: &str, name: &str, position: i64, enabled: bool) -> Draft {
        Draft {
            origin: origin.into(),
            name: normalize_name(name),
            position,
            enabled,
            match_all: true,
            stop: false,
            conditions: Vec::new(),
            exceptions: Vec::new(),
            actions: Vec::new(),
            dropped: None,
            notes: Vec::new(),
        }
    }

    fn drop_rule(&mut self, reason: LossReason) {
        if self.dropped.is_none() {
            self.dropped = Some(reason);
        }
    }

    fn drop_part(&mut self, reason: LossReason) {
        self.notes.push((LossEffect::PartDropped, reason));
    }

    fn dropped_since(&self, from: usize) -> Option<&LossReason> {
        self.notes
            .get(from..)?
            .iter()
            .find_map(|(effect, reason)| (*effect == LossEffect::PartDropped).then_some(reason))
    }

    fn approximate(&mut self, reason: LossReason) {
        self.notes.push((LossEffect::Approximated, reason));
    }

    fn keyword(&mut self, source: &str) -> Option<Box<str>> {
        let keyword = keyword(source)?;
        if *keyword != *source {
            self.approximate(LossReason::Keyword(source.into()));
        }
        Some(keyword)
    }

    fn redirect<'s>(&mut self, sources: impl IntoIterator<Item = &'s str>, keep_copy: bool) {
        let mut addresses: Vec<Box<str>> = Vec::new();
        for source in sources {
            match SmtpAddress::extract(source) {
                Some(address) => {
                    let mut address = address.into_string();
                    address.make_ascii_lowercase();
                    if !addresses.iter().any(|seen| **seen == *address) {
                        addresses.push(address.into_boxed_str());
                    }
                }
                None if source.trim().is_empty() => {}
                None => self.drop_part(LossReason::RedirectAddress(source.trim().into())),
            }
        }
        if !addresses.is_empty() {
            self.actions.push(Action::Redirect {
                addresses,
                keep_copy,
            });
        }
    }

    fn check(&self, caps: RuleCaps) -> Option<LossReason> {
        if self.actions.is_empty()
            && (!self.stop
                || self
                    .notes
                    .iter()
                    .any(|(effect, _)| *effect == LossEffect::PartDropped))
        {
            return Some(LossReason::NoActions);
        }
        for (list, count) in [
            ("conditions", self.conditions.len()),
            ("exceptions", self.exceptions.len()),
            ("actions", self.actions.len()),
        ] {
            if count > MAX_ITEMS {
                return Some(LossReason::TooMany { list, count });
            }
        }
        for condition in self.conditions.iter().chain(&self.exceptions) {
            let values = condition.values();
            if values.len() > MAX_VALUES {
                return Some(LossReason::TooManyValues(values.len()));
            }
            if !matches!(condition, Condition::Address { .. })
                && values.iter().any(|value| value.len() > MAX_TEXT)
            {
                return Some(LossReason::ValueTooLong);
            }
        }
        for action in &self.actions {
            let values = action.values();
            let limit = match action {
                Action::Redirect { .. } => MAX_REDIRECT_ADDRESSES,
                _ => MAX_VALUES,
            };
            if values.len() > limit {
                return Some(LossReason::TooManyValues(values.len()));
            }
        }
        let redirects: usize = self.actions.iter().map(Action::redirects).sum();
        if self.enabled && redirects > caps.redirects {
            return Some(LossReason::TooManyRedirects {
                count: redirects,
                limit: caps.redirects,
            });
        }
        None
    }

    fn rule(self) -> Map<String, Value> {
        let mut rule = Map::with_capacity(6);
        rule.insert("isEnabled".into(), Value::Bool(self.enabled));
        rule.insert(
            "matchAll".into(),
            Value::Bool(self.match_all || self.conditions.len() < 2),
        );
        rule.insert("stopProcessing".into(), Value::Bool(self.stop));
        rule.insert(
            "conditions".into(),
            indexed(self.conditions.iter().map(Condition::wire)),
        );
        rule.insert(
            "exceptions".into(),
            indexed(self.exceptions.iter().map(Condition::wire)),
        );
        rule.insert(
            "actions".into(),
            indexed(self.actions.iter().map(Action::wire)),
        );
        rule
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardCopy {
    Keep,
    KeepRead,
    Trash,
    None,
}

pub fn forwarding(
    origin: &str,
    name: &str,
    addresses: &[&str],
    copy: ForwardCopy,
    caps: RuleCaps,
) -> Converted {
    let mut draft = Draft::new(origin, name, 0, true);
    draft.redirect(addresses.iter().copied(), copy != ForwardCopy::None);
    if !draft.actions.is_empty() {
        match copy {
            ForwardCopy::Keep | ForwardCopy::None => {}
            ForwardCopy::KeepRead => draft.actions.push(Action::MarkAsRead),
            ForwardCopy::Trash => draft.actions.push(Action::MoveToTrash),
        }
    }
    Converted::from_drafts(vec![draft], caps)
}

impl Converted {
    fn from_drafts(mut drafts: Vec<Draft>, caps: RuleCaps) -> Converted {
        drafts.sort_by_key(|draft| draft.position);
        let mut converted = Converted::default();
        let mut names: HashSet<Box<str>> = HashSet::with_capacity(drafts.len());
        let mut candidate = String::new();
        for mut draft in drafts {
            if let Some(mut reason) = draft.dropped.take().or_else(|| draft.check(caps)) {
                if reason == LossReason::NoActions
                    && let Some((_, part)) = draft
                        .notes
                        .iter_mut()
                        .find(|(effect, _)| *effect == LossEffect::PartDropped)
                {
                    reason = mem::replace(part, LossReason::NoActions);
                }
                converted.losses.push(RuleLoss {
                    rule: draft.name,
                    effect: LossEffect::RuleDropped,
                    reason,
                });
                continue;
            }
            let name = unique_name(&draft.name, &names, &mut candidate);
            names.insert(name.clone());
            converted
                .losses
                .extend(draft.notes.drain(..).map(|(effect, reason)| RuleLoss {
                    rule: draft.name.clone(),
                    effect,
                    reason,
                }));
            let position = draft.position;
            converted.rules.push(Keyed {
                origin: mem::take(&mut draft.origin),
                row: MailRuleRow {
                    position,
                    name,
                    rule: draft.rule(),
                },
            });
        }
        converted
    }
}

fn unique_name(base: &str, taken: &HashSet<Box<str>>, candidate: &mut String) -> Box<str> {
    if !taken.contains(base) {
        return base.into();
    }
    (2u32..)
        .find_map(|n| {
            candidate.clear();
            let suffix_len = n.ilog10() as usize + 4;
            let kept: usize = base
                .char_indices()
                .take_while(|(at, c)| at + c.len_utf8() + suffix_len <= MAX_NAME)
                .map(|(_, c)| c.len_utf8())
                .sum();
            let _ = write!(candidate, "{} ({n})", base.get(..kept).unwrap_or(base));
            (!taken.contains(candidate.as_str())).then(|| candidate.as_str().into())
        })
        .unwrap_or_else(|| base.into())
}

fn normalize_name(name: &str) -> Box<str> {
    let mut normalized: String = name.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
    let trimmed = normalized.trim();
    if trimmed.len() != normalized.len() {
        normalized = trimmed.to_owned();
    }
    if normalized.len() > MAX_NAME {
        let end = normalized
            .char_indices()
            .map(|(at, c)| at + c.len_utf8())
            .take_while(|end| *end <= MAX_NAME)
            .last()
            .unwrap_or(0);
        normalized.truncate(end);
        normalized.truncate(normalized.trim_end().len());
    }
    if normalized.is_empty() {
        normalized.push_str("Rule");
    }
    normalized.into_boxed_str()
}

fn values<'s>(values: impl IntoIterator<Item = &'s str>) -> Vec<Box<str>> {
    let mut out: Vec<Box<str>> = Vec::new();
    let mut stripped = String::new();
    for value in values {
        let value = if value.contains(['\r', '\n']) {
            stripped.clear();
            stripped.extend(value.chars().filter(|c| !matches!(c, '\r' | '\n')));
            stripped.trim()
        } else {
            value.trim()
        };
        if !value.is_empty() && !out.iter().any(|seen| **seen == *value) {
            out.push(value.into());
        }
    }
    out
}

fn header_name(name: &str) -> Option<Box<str>> {
    let name: String = name
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (!name.is_empty()
        && name.len() <= MAX_TEXT
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')))
    .then(|| name.into_boxed_str())
}

fn domain(value: &str) -> Option<Box<str>> {
    let value = value.trim();
    let domain = value.strip_prefix('@').unwrap_or(value);
    (!domain.is_empty()
        && !domain.contains(|c: char| c.is_whitespace() || matches!(c, '*' | '?' | '\\' | '@')))
    .then(|| domain.to_ascii_lowercase().into_boxed_str())
}

fn keyword(source: &str) -> Option<Box<str>> {
    let mut keyword = String::with_capacity(source.len().min(MAX_KEYWORD));
    for c in source.trim().chars() {
        if keyword.len() == MAX_KEYWORD {
            break;
        }
        keyword.push(if is_atom_char(c) { c } else { '_' });
    }
    (!keyword.is_empty()).then(|| keyword.into_boxed_str())
}

fn is_atom_char(c: char) -> bool {
    matches!(c, '\x21'..='\x7e') && !matches!(c, '(' | ')' | '{' | ']' | '%' | '*' | '"' | '\\')
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/rules/tests.rs"]
mod tests;
