/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use serde_json::{Map, Value, json};

use super::mark::SET_TOO_LARGE;
use super::sieve_map::reserved_renames;
use super::target::{ClientId, Maps, TargetJson};
use super::uploader::Uploader;
use super::{Exporter, Plan};
use crate::archive::state::export::{DIGEST_LEN, DigestName, RefusalReason};
use crate::archive::{BlobId, LocalId};
use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::jmap::request::{Request, SetRequest, URN_VACATION_RESPONSE};
use crate::jmap::wire::vacation_response::VacationResponse;
use crate::sieve::rewrite::{MANAGED_SCRIPT, MailboxMap, Rewrite, Rewritten, SieveIssue};
use crate::sync::TypeCounts;
use crate::sync::jmap_map::SieveRow;
use crate::types::ObjectType;

pub(super) const SIEVE_MEDIA_TYPE: &str = "application/sieve";
pub(super) const IS_ACTIVE: &str = "isActive";

struct TargetScript {
    id: String,
    blob: Option<String>,
}

struct MatchedScript<'a> {
    name: &'a str,
    target: &'a TargetScript,
    blob: BlobId,
    rewritten: &'a Rewritten<'a>,
    digest: &'a [u8; DIGEST_LEN],
}

impl Exporter<'_> {
    pub(super) fn reconcile_sieve(
        &self,
        maps: &Maps,
        counts: &mut TypeCounts,
    ) -> Result<Plan, Error> {
        let ty = ObjectType::SieveScript;
        let target_has_vacation = self
            .account
            .session()
            .may_support(self.account.account_id(), URN_VACATION_RESPONSE);
        let targets = self.get_all(ty)?;
        let mut target_by_name: HashMap<String, TargetScript> =
            HashMap::with_capacity(targets.len());
        let mut target_active_is_reserved = false;
        for t in &targets {
            let t = TargetJson(t);
            if let (Some(id), Some(name)) = (t.id(), t.text("name")) {
                if t.flag(IS_ACTIVE) == Some(true) {
                    target_active_is_reserved = name.eq_ignore_ascii_case(MANAGED_SCRIPT)
                        || (target_has_vacation && VacationResponse::is_reserved_script_name(name));
                }
                target_by_name.insert(
                    name.to_owned(),
                    TargetScript {
                        id: id.to_owned(),
                        blob: t.text("blobId").map(str::to_owned),
                    },
                );
            }
        }

        let vacation_exported =
            target_has_vacation && self.store.vacation().exists().map_err(Error::partial)?;

        let mut locals = self.sieve_locals()?;
        if vacation_exported {
            let before = locals.len();
            locals.retain(|(_, row)| {
                !row.name
                    .as_deref()
                    .is_some_and(VacationResponse::is_reserved_script_name)
            });
            counts.skipped += (before - locals.len()) as u64;
        }
        if locals.is_empty() {
            return Ok(Plan::default());
        }

        let renames = reserved_renames(&locals);
        if !renames.is_empty() {
            let mut list = String::new();
            for (from, to) in &renames {
                let sep = if list.is_empty() { "" } else { ", " };
                let _ = write!(list, "{sep}\"{from}\" as \"{to}\"");
            }
            self.options.logger.warn(format_args!(
                "sieve scripts named after the target's reserved \"managed\" script are exported under new names: {list}"
            ));
        }
        let mut mailboxes: Option<MailboxMap> = None;
        let mut active_target: Option<String> = None;
        let mut uploader = Uploader::new(self);
        let mut exported_names: Vec<&str> = Vec::with_capacity(locals.len());
        for (local, row) in &locals {
            let name = row.name.as_deref().map(|name| {
                renames
                    .iter()
                    .find(|(from, _)| **from == *name)
                    .map_or(name, |(_, to)| to)
            });
            exported_names.extend(name);
            let mailbox_map = match mailboxes {
                Some(ref map) => map,
                None => mailboxes.insert(self.sieve_mailboxes(maps)?),
            };
            let source = uploader.bytes(row.blob)?;
            let rewritten = Rewrite {
                mailboxes: mailbox_map,
                inject_managed_include: row.is_active,
                renamed_scripts: &renames,
            }
            .apply(&source);
            let digest = *blake3::hash(&rewritten.script).as_bytes();
            let matched = name.and_then(|n| Some((n, target_by_name.get(n)?)));
            let target_id = if let Some((name, target)) = matched {
                let script = MatchedScript {
                    name,
                    target,
                    blob: row.blob,
                    rewritten: &rewritten,
                    digest: &digest,
                };
                self.refresh_matched_sieve(&script, &mut uploader, counts)?;
                target.id.clone()
            } else {
                if !self.is_dry_run()
                    && let Some(mailbox) = rewritten.unmapped_mailbox()
                {
                    self.options.logger.warn(format_args!(
                        "sieve script \"{}\" not created: folder \"{mailbox}\" was not exported in this run; export again with mailboxes",
                        name.unwrap_or_default()
                    ));
                    counts.failed += 1;
                    self.item_failed(ty, *local)?;
                    continue;
                }
                let cid = ClientId::object(*local);
                self.report_sieve_issues(name.unwrap_or_default(), &rewritten.report);
                let build = |up: &mut Uploader<'_>| -> Result<Value, Error> {
                    let blob_id = match &rewritten.script {
                        Cow::Borrowed(bytes) => {
                            up.upload_held(row.blob, bytes, SIEVE_MEDIA_TYPE)?
                        }
                        Cow::Owned(bytes) => up.upload_bytes(bytes, SIEVE_MEDIA_TYPE)?,
                    };
                    let mut obj = Map::new();
                    if let Some(n) = name {
                        obj.insert("name".to_owned(), Value::String(n.to_owned()));
                    }
                    obj.insert("blobId".to_owned(), Value::String(blob_id.0));
                    Ok(Value::Object(obj))
                };
                uploader.clear_touched();
                let wire = build(&mut uploader)?;
                let outcome = self.create(ty, vec![(cid.clone(), wire)])?;
                let outcome =
                    self.retry_if_blob_missing(ty, &cid, &mut uploader, outcome, build)?;
                match outcome
                    .created
                    .first()
                    .and_then(|(_, v)| TargetJson(v).id())
                {
                    Some(id) => {
                        counts.created += 1;
                        if let Some(n) = name {
                            if !self.is_dry_run() {
                                self.store
                                    .export_state(self.target)
                                    .set_digest(DigestName::Sieve(n), &digest)
                                    .map_err(Error::partial)?;
                            }
                            target_by_name.insert(
                                n.to_owned(),
                                TargetScript {
                                    id: id.to_owned(),
                                    blob: None,
                                },
                            );
                        }
                        id.to_owned()
                    }
                    None => {
                        let mut too_large = None;
                        for (cid, err) in &outcome.not_created {
                            self.options
                                .logger
                                .warn(format_args!("sieve script {cid} not created: {err}"));
                            if TargetJson(err).error_type() == Some(SET_TOO_LARGE) {
                                too_large = Some(err);
                            }
                        }
                        match too_large {
                            Some(err) => {
                                counts.skipped += 1;
                                self.refuse(ty, *local, RefusalReason::OverSize, &err.to_string())?;
                            }
                            None => {
                                counts.failed += 1;
                                self.item_failed(ty, *local)?;
                            }
                        }
                        continue;
                    }
                }
            };
            if row.is_active {
                active_target = Some(target_id);
            }
        }

        let deactivate = active_target.is_none()
            && !target_active_is_reserved
            && locals.iter().all(|(_, row)| !row.is_active);
        if !self.is_dry_run() {
            self.options.cancel.check()?;
            let account_id = self.account.account_id();
            let args = if let Some(id) = &active_target {
                json!({ "accountId": account_id, "onSuccessActivateScript": id })
            } else if deactivate {
                json!({ "accountId": account_id, "onSuccessDeactivateScript": true })
            } else {
                json!({ "accountId": account_id })
            };
            let mut req = Request::new();
            req.call("SieveScript/set", args, "a");
            if let Err(e) = self.account.send(&req) {
                self.options
                    .logger
                    .warn(format_args!("sieve script activation failed: {e}"));
            }
        }

        let local_names: HashSet<&str> = exported_names.into_iter().collect();
        let mut prune_candidates: Vec<String> = target_by_name
            .iter()
            .filter(|(name, _)| {
                !local_names.contains(name.as_str()) && !name.eq_ignore_ascii_case(MANAGED_SCRIPT)
            })
            .filter(|(name, _)| {
                !(target_has_vacation && VacationResponse::is_reserved_script_name(name))
            })
            .map(|(_, target)| target.id.clone())
            .collect();
        prune_candidates.sort_unstable();

        Ok(Plan {
            prune_candidates,
            active_sieve_target: active_target,
            ..Plan::default()
        })
    }

    fn refresh_matched_sieve(
        &self,
        script: &MatchedScript<'_>,
        uploader: &mut Uploader<'_>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let key = DigestName::Sieve(script.name);
        let state = self.store.export_state(self.target);
        if state.digest(key).map_err(Error::partial)?.as_ref() == Some(script.digest) {
            counts.skipped += 1;
            return Ok(());
        }
        if let Some(mailbox) = script.rewritten.unmapped_mailbox() {
            self.options.logger.warn(format_args!(
                "sieve script \"{}\" is left as it is on the target: folder \"{mailbox}\" was not exported in this run",
                script.name
            ));
            counts.skipped += 1;
            return Ok(());
        }
        let current = match &script.target.blob {
            Some(blob) => match self.account.download(blob, SIEVE_MEDIA_TYPE, script.name) {
                Ok(bytes) => Some(bytes),
                Err(e) => return self.sieve_refresh_failed(script.name, "read", e, counts),
            },
            None => None,
        };
        if current.as_deref() == Some(&*script.rewritten.script) {
            if !self.is_dry_run() {
                state
                    .set_digest(key, script.digest)
                    .map_err(Error::partial)?;
            }
            counts.skipped += 1;
            return Ok(());
        }
        self.report_sieve_issues(script.name, &script.rewritten.report);
        if self.is_dry_run() {
            counts.updated += 1;
            return Ok(());
        }
        let uploaded = match &script.rewritten.script {
            Cow::Borrowed(bytes) => uploader.upload_held(script.blob, bytes, SIEVE_MEDIA_TYPE),
            Cow::Owned(bytes) => uploader.upload_bytes(bytes, SIEVE_MEDIA_TYPE),
        };
        let blob_id = match uploaded {
            Ok(blob_id) => blob_id,
            Err(e) => return self.sieve_refresh_failed(script.name, "uploaded", e, counts),
        };
        let mut update = Map::with_capacity(1);
        update.insert(script.target.id.clone(), json!({ "blobId": blob_id.0 }));
        let outcome = match self.set(
            ObjectType::SieveScript.jmap_name(),
            SetRequest {
                update: Some(Value::Object(update)),
                ..Default::default()
            },
        ) {
            Ok(outcome) => outcome,
            Err(e) => return self.sieve_refresh_failed(script.name, "updated", e, counts),
        };
        counts.updated += outcome.updated.len() as u64;
        for (id, err) in &outcome.not_updated {
            self.options
                .logger
                .warn(format_args!("sieve script {id} not updated: {err}"));
            counts.failed += 1;
        }
        if outcome.not_updated.is_empty() && !outcome.updated.is_empty() {
            state
                .set_digest(key, script.digest)
                .map_err(Error::partial)?;
        }
        Ok(())
    }

    fn sieve_refresh_failed(
        &self,
        name: &str,
        step: &str,
        e: JmapError,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        match e {
            JmapError::Cancelled(_)
            | JmapError::Auth(_)
            | JmapError::Connect(_)
            | JmapError::Sqlite(_) => Err(e.into()),
            e => {
                self.options
                    .logger
                    .warn(format_args!("sieve script \"{name}\" not {step}: {e}"));
                counts.failed += 1;
                Ok(())
            }
        }
    }

    fn report_sieve_issues(&self, script: &str, report: &[SieveIssue]) {
        for issue in report {
            match issue {
                SieveIssue::UnknownMailbox(mailbox) => self.options.logger.warn(format_args!(
                    "sieve script \"{script}\": folder \"{mailbox}\" is not on the target; the name is kept"
                )),
                SieveIssue::UnmappedMailbox(mailbox) => self.options.logger.warn(format_args!(
                    "sieve script \"{script}\": folder \"{mailbox}\" was not exported in this run; the name is kept"
                )),
                SieveIssue::UnknownMailboxId(id) => self.options.logger.warn(format_args!(
                    "sieve script \"{script}\": mailboxidexists tests the folder id \"{id}\", which is not a folder of this archive; the id is kept and may name another folder on the target"
                )),
                SieveIssue::Dynamic { line } => self.options.logger.warn(format_args!(
                    "sieve script \"{script}\" line {line}: a folder name built from variables or encoded characters is kept as is"
                )),
                SieveIssue::GlobalInclude(included) => self.options.logger.warn(format_args!(
                    "sieve script \"{script}\": global script \"{included}\" is not migrated"
                )),
                SieveIssue::Unparsable { line } => self.options.logger.warn(format_args!(
                    "sieve script \"{script}\" line {line}: the script could not be read; uploaded unchanged"
                )),
                SieveIssue::UnparsableActive { line } => self.options.logger.warn(format_args!(
                    "sieve script \"{script}\" line {line}: the active script could not be read and is uploaded unchanged without the managed include; a vacation response or mail rule set on the target later will deactivate it"
                )),
            }
        }
    }

    pub(super) fn sieve_locals(&self) -> Result<Vec<(LocalId, SieveRow)>, Error> {
        let mut stmt = self
            .store
            .connection()
            .prepare(SieveRow::SELECT)
            .map_err(Error::partial)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, SieveRow::from_row(row))))
            .map_err(Error::partial)?;
        let rows: Vec<_> = rows.collect::<Result<_, _>>().map_err(Error::partial)?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, sieve) in rows {
            out.push((id, sieve?));
        }
        Ok(out)
    }
}
