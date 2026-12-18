/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod import;
mod patch;
mod watermark;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::mem;

use rusqlite::{Params, params};
use serde_json::{Map, Value, json};
use smallvec::SmallVec;
use time::format_description::well_known::Rfc3339 as Rfc3339Format;
use time::{OffsetDateTime, UtcOffset};

use self::import::SingleImport;
use self::patch::{Matched, Patcher, TargetRead, TargetState};
use self::watermark::{Floors, Settled};
use super::blobpool::UploadPool;
use super::mark::{CANDIDATE, Candidates, ItemError, SET_TOO_LARGE};
use super::target::{ClientId, Maps, TargetJson};
use super::uploader::Uploader;
use super::{ExportMode, Exporter, Plan, UpdateMatched};
use crate::archive::state::export::{RefusalReason, RetryKind};
use crate::archive::{BlobId, LocalId};
use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::jmap::request::Request;
use crate::jmap::wire::JmapId;
use crate::logging::{ByteSize, Counted};
use crate::sync::dates::Rfc3339;
use crate::sync::jmap_map::EmailRow;
use crate::sync::keys::{CopyKind, EmailIndex, EmailKey, LocalGroup, LocalGroups};
use crate::sync::{NotCopied, TypeCounts};
use crate::types::ObjectType;

const EMAIL_MIME: &str = "message/rfc822";
const EMAIL_PARSE_MAX_ITEMS: usize = 10;
const EMAIL_KEY_PROPERTIES: [&str; 5] = ["messageId", "from", "subject", "sentAt", "to"];
const DISPOSAL_SELECT: &str = "SELECT id FROM mailboxes WHERE role IN ('trash', 'junk')";
const MAILBOX_EXISTS: &str = "SELECT EXISTS(SELECT 1 FROM mailboxes WHERE id = ?1)";
const NO_MAILBOX: &str = "noMailbox";
const COMBINED_FLAGS: &str = "Messages kept in several folders under one Message-ID with different flags per folder are one message on the target, filed in each of those folders, with the flags combined: read or flagged in one folder means read or flagged in all of them";

struct LocalEmail {
    id: LocalId,
    row: EmailRow,
}

struct Locals(Vec<LocalEmail>);

impl Locals {
    fn row(&self, local: LocalId) -> Option<&EmailRow> {
        let at = self.0.binary_search_by_key(&local, |l| l.id).ok()?;
        self.0.get(at).map(|l| &l.row)
    }
}

#[derive(Default)]
struct DisposalMailboxes(SmallVec<[LocalId; 2]>);

impl DisposalMailboxes {
    fn contains(&self, mailbox: LocalId) -> bool {
        self.0.contains(&mailbox)
    }

    fn kind(&self, row: &EmailRow) -> CopyKind {
        let mailboxes = row.mailboxes.as_slice();
        if !mailboxes.is_empty() && mailboxes.iter().all(|m| self.contains(*m)) {
            CopyKind::Disposal
        } else {
            CopyKind::Live
        }
    }
}

struct Desired {
    mailboxes: SmallVec<[LocalId; 2]>,
    keywords: Map<String, Value>,
}

impl Desired {
    fn of(group: &Group, locals: &Locals, disposal: &DisposalMailboxes) -> Option<Desired> {
        let mut mailboxes: SmallVec<[LocalId; 2]> = SmallVec::new();
        let mut keywords = Map::new();
        for local in group.kept() {
            let row = locals.row(*local)?;
            for mailbox in row.mailboxes.as_slice() {
                if !mailboxes.contains(mailbox) {
                    mailboxes.push(*mailbox);
                }
            }
            for keyword in &row.keywords {
                if !keywords.contains_key(keyword) {
                    keywords.insert(keyword.clone(), Value::Bool(true));
                }
            }
        }
        if mailboxes.iter().any(|m| !disposal.contains(*m)) {
            mailboxes.retain(|m| !disposal.contains(*m));
        }
        Some(Desired {
            mailboxes,
            keywords,
        })
    }
}

#[derive(Default)]
struct Combined {
    copies: u64,
    differing: u64,
}

type Groups = LocalGroups<BlobId>;
type Group = LocalGroup<BlobId>;

impl Groups {
    fn from_locals(locals: &Locals, disposal: &DisposalMailboxes) -> Groups {
        let mut groups = Groups::default();
        for local in &locals.0 {
            let key = EmailIndex::from_json(&local.row.message_match).key();
            groups.insert(key, local.row.blob, local.id, disposal.kind(&local.row));
        }
        groups
    }

    fn combined(&self, locals: &Locals) -> Combined {
        let mut combined = Combined::default();
        for group in self.iter().flat_map(|(_, groups)| groups) {
            let Some((first, rest)) = group.kept().split_first() else {
                continue;
            };
            if rest.is_empty() {
                continue;
            }
            combined.copies += rest.len() as u64;
            let Some(first) = locals.row(*first) else {
                continue;
            };
            if rest
                .iter()
                .filter_map(|local| locals.row(*local))
                .any(|row| {
                    row.keywords.len() != first.keywords.len()
                        || row.keywords.iter().any(|k| !first.keywords.contains(k))
                })
            {
                combined.differing += 1;
            }
        }
        combined
    }

    fn creates<'g, 't>(
        &'g self,
        targets: &'t TargetEmails,
        exported: &Exported,
        counts: &mut TypeCounts,
    ) -> Creates<'g, 't> {
        let mut creates = Creates::default();
        let mut sorted: Vec<&Group> = Vec::new();
        for (key, local) in self.iter() {
            let on_target = usize::try_from(targets.count(key)).unwrap_or(usize::MAX);
            let check = if on_target == 0 {
                ParseCheck::Check
            } else {
                ParseCheck::Skip
            };
            match (local, on_target) {
                (_, 0) => creates
                    .list
                    .extend(local.iter().map(|group| Create { group, check })),
                ([group], 1) => match targets.single(key) {
                    Some(target) => creates.matched.push(Matched { group, target }),
                    None => counts.skipped += 1,
                },
                (_, t) if t < local.len() => {
                    sorted.clear();
                    sorted.extend(local);
                    sorted.sort_unstable_by(|a, b| {
                        let (a_done, b_done) =
                            (exported.contains(a.lead()), exported.contains(b.lead()));
                        a_done.cmp(&b_done).then_with(|| {
                            if a_done {
                                b.lead().cmp(&a.lead())
                            } else {
                                a.lead().cmp(&b.lead())
                            }
                        })
                    });
                    let (create, matched) = sorted.split_at(local.len() - t);
                    creates
                        .list
                        .extend(create.iter().map(|&group| Create { group, check }));
                    counts.skipped += matched.len() as u64;
                }
                (_, t) if t == local.len() => counts.skipped += local.len() as u64,
                _ => {
                    creates.ambiguous += 1;
                    counts.skipped += local.len() as u64;
                }
            }
        }
        creates.list.sort_unstable_by_key(|c| c.group.lead());
        creates
    }
}

#[derive(Default)]
struct TargetSlot {
    count: u32,
    state: Option<Box<TargetState>>,
}

#[derive(Default)]
struct TargetEmails(HashMap<EmailKey, TargetSlot>);

struct Exported {
    mark: LocalId,
    retried: HashSet<LocalId>,
}

impl Exported {
    fn none() -> Exported {
        Exported {
            mark: LocalId::from_raw(0),
            retried: HashSet::new(),
        }
    }

    fn contains(&self, lead: LocalId) -> bool {
        lead <= self.mark && !self.retried.contains(&lead)
    }
}

impl TargetEmails {
    fn count(&self, key: &EmailKey) -> u32 {
        self.0.get(key).map_or(0, |slot| slot.count)
    }

    fn single(&self, key: &EmailKey) -> Option<&TargetState> {
        self.0
            .get(key)
            .filter(|slot| slot.count == 1)
            .and_then(|slot| slot.state.as_deref())
    }

    fn contains(&self, key: &EmailKey) -> bool {
        self.0.contains_key(key)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParseCheck {
    Skip,
    Check,
}

struct Create<'g> {
    group: &'g Group,
    check: ParseCheck,
}

impl EmailIndex {
    fn from_target(v: &Value) -> EmailIndex {
        let addresses = |k: &str| -> Vec<String> {
            v.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.get("email").and_then(Value::as_str).map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let mids: Vec<String> = v
            .get("messageId")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        EmailIndex::new(
            &mids,
            &addresses("from"),
            v.get("subject").and_then(Value::as_str).unwrap_or(""),
            v.get("sentAt").and_then(Value::as_str).unwrap_or(""),
            &addresses("to"),
        )
    }
}

impl Exporter<'_> {
    pub(super) fn reconcile_emails(
        &self,
        maps: &Maps,
        counts: &mut TypeCounts,
    ) -> Result<Plan, Error> {
        let ty = ObjectType::Email;
        let candidates = self.candidates(ty)?;
        let locals = self.email_locals(ty, candidates)?;
        let targets = match self.export_mode {
            ExportMode::CreateOnly { received_after } => {
                if locals.0.is_empty() {
                    return Ok(Plan::default());
                }
                self.new_email_targets(
                    &locals,
                    *received_after,
                    candidates.pending_to.is_some(),
                    counts,
                )?
            }
            ExportMode::Full { update_matched } => {
                self.email_targets(None, TargetRead::from(*update_matched))?
            }
        };
        let disposal = self.disposal_mailboxes()?;
        let groups = Groups::from_locals(&locals, &disposal);
        let exported = match self.export_mode {
            ExportMode::Full { .. } => {
                let state = self.store.export_state(self.target);
                Exported {
                    mark: state
                        .mark(ty)
                        .map_err(Error::partial)?
                        .map_or(LocalId::from_raw(0), |mark| mark.last_id),
                    retried: state
                        .retries(ty)
                        .map_err(Error::partial)?
                        .into_iter()
                        .filter(|retry| retry.kind == RetryKind::Create)
                        .map(|retry| retry.local)
                        .collect(),
                }
            }
            _ => Exported::none(),
        };
        let creates = groups.creates(&targets, &exported, counts);
        if creates.ambiguous > 0 {
            self.options.logger.warn(format_args!(
                "{} message keys match several emails on the target; their emails are skipped",
                creates.ambiguous
            ));
        }

        let mut batch = EmailBatch {
            exporter: self,
            uploader: Uploader::new(self),
            pool: (!self.is_dry_run()).then(|| UploadPool::new(self, EMAIL_MIME)),
            maps,
            counts,
            targets: &targets,
            locals: &locals,
            disposal: &disposal,
            failures: Vec::new(),
            refused: self.refused(ty)?,
            size: self.account.limits().objects_per_set(),
        };
        let top = locals.0.last().map_or(LocalId::from_raw(0), |l| l.id);
        let keeps_marks = self.export_mode.is_create_only();
        let writes = !self.is_dry_run();
        let state = self.store.export_state(self.target);
        let floors = (keeps_marks && writes).then(|| Floors::new(&creates.list, top));
        let now = Rfc3339::now();
        let mut settled = Settled::new(state)?;
        let mut done = 0;
        let mut rest = creates.list.as_slice();
        while !rest.is_empty() {
            let (chunk, tail) = rest.split_at(batch.size.min(rest.len()));
            done += chunk.len();
            if let Some(floors) = &floors {
                state
                    .begin_chunk(ty, floors.mark_after(done), &now)
                    .map_err(Error::partial)?;
            }
            batch.export_chunk(chunk)?;
            if floors.is_some() {
                crate::failpoint!(self.options.failpoints, "export.after_chunk_before_mark");
                let tx = self.store.begin().map_err(Error::partial)?;
                settled.record(
                    tx.store().export_state(self.target),
                    chunk,
                    &mut batch.failures,
                    &now,
                )?;
                tx.commit().map_err(Error::partial)?;
            }
            rest = tail;
            if !rest.is_empty() {
                self.checkpoint()?;
            }
        }
        let patch_failed = if matches!(
            self.export_mode,
            ExportMode::Full {
                update_matched: UpdateMatched::Keywords
            }
        ) {
            Patcher {
                exporter: self,
                maps,
                locals: &locals,
                disposal: &disposal,
            }
            .run(&creates.matched, batch.counts)?
        } else {
            0
        };
        if writes && (keeps_marks || (batch.failures.is_empty() && patch_failed == 0)) {
            let tx = self.store.begin().map_err(Error::partial)?;
            tx.store()
                .export_state(self.target)
                .close_mark(ty, top, &settled.failed, &now)
                .map_err(Error::partial)?;
            tx.commit().map_err(Error::partial)?;
        }
        let combined = groups.combined(&locals);
        let mut plan = Plan::default();
        if combined.copies > 0 {
            self.options.logger.info(format_args!(
                "{} the same message as a copy in another folder (one Message-ID); the target keeps one message filed in each of those folders",
                Counted::new(
                    combined.copies,
                    "archived email copy is",
                    "archived email copies are"
                )
            ));
        }
        if combined.differing > 0 {
            self.options.logger.warn(format_args!(
                "{} in several folders with different flags per folder; the target keeps one message with the flags combined",
                Counted::new(
                    combined.differing,
                    "message is kept",
                    "messages are kept"
                )
            ));
            plan.not_copied.push(NotCopied::note(COMBINED_FLAGS));
        }
        Ok(plan)
    }

    fn new_email_targets(
        &self,
        locals: &Locals,
        received_after: OffsetDateTime,
        uncertain: bool,
        counts: &mut TypeCounts,
    ) -> Result<TargetEmails, Error> {
        let after = received_after
            .to_offset(UtcOffset::UTC)
            .replace_nanosecond(0)
            .map_err(Error::partial)?;
        let wire = after.format(&Rfc3339Format).map_err(Error::partial)?;
        let late = locals
            .0
            .iter()
            .filter(|l| {
                !OffsetDateTime::parse(&l.row.received_at, &Rfc3339Format)
                    .is_ok_and(|at| at > after)
            })
            .count();
        if late > 0 {
            counts.late_old += late as u64;
            self.options.logger.note(format_args!(
                "{late} new emails were received before {wire} (late old items); checking them against every target email"
            ));
        }
        if late > 0 || uncertain {
            return self.email_targets(None, TargetRead::Keys);
        }
        self.email_targets(Some(&json!({ "after": wire })), TargetRead::Keys)
    }

    fn email_targets(
        &self,
        filter: Option<&Value>,
        read: TargetRead,
    ) -> Result<TargetEmails, Error> {
        let ty = ObjectType::Email;
        let targets = self.query_get_filtered(ty, Some(read.properties()), filter)?;
        let mut indices: Vec<EmailIndex> = targets.iter().map(EmailIndex::from_target).collect();
        let fallback_ids: Vec<JmapId> = targets
            .iter()
            .zip(&indices)
            .filter(|(_, i)| i.mids.is_empty())
            .filter_map(|(v, _)| TargetJson(v).id().map(|id| JmapId(id.to_owned())))
            .collect();
        if !fallback_ids.is_empty() {
            let got = self.account.get::<Value>(
                ty.jmap_name(),
                &fallback_ids,
                Some(&EMAIL_KEY_PROPERTIES),
            )?;
            let by_id: HashMap<&str, &Value> = got
                .list
                .iter()
                .filter_map(|v| TargetJson(v).id().map(|i| (i, v)))
                .collect();
            for (v, slot) in targets.iter().zip(indices.iter_mut()) {
                if let Some(full) = TargetJson(v).id().and_then(|i| by_id.get(i)) {
                    *slot = EmailIndex::from_target(full);
                }
            }
        }
        let mut out = TargetEmails::default();
        for (v, index) in targets.iter().zip(&indices) {
            let slot = out.0.entry(index.key()).or_default();
            slot.count += 1;
            if read == TargetRead::State && slot.count == 1 {
                slot.state = TargetState::from_target(v).map(Box::new);
            }
        }
        Ok(out)
    }

    fn disposal_mailboxes(&self) -> Result<DisposalMailboxes, Error> {
        let mut stmt = self
            .store
            .connection()
            .prepare(DISPOSAL_SELECT)
            .map_err(Error::partial)?;
        stmt.query_map([], |r| r.get(0))
            .and_then(Iterator::collect)
            .map(DisposalMailboxes)
            .map_err(Error::partial)
    }

    fn archive_holds_any(&self, mailboxes: &[LocalId]) -> Result<bool, Error> {
        let mut stmt = self
            .store
            .connection()
            .prepare_cached(MAILBOX_EXISTS)
            .map_err(Error::partial)?;
        for mailbox in mailboxes {
            if stmt
                .query_row(params![mailbox], |row| row.get::<_, bool>(0))
                .map_err(Error::partial)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn email_locals(&self, ty: ObjectType, candidates: Candidates) -> Result<Locals, Error> {
        let sql = format!("{} WHERE {CANDIDATE}", EmailRow::SELECT);
        self.collect_locals(&sql, self.candidate_params(ty, candidates))
    }

    fn collect_locals(&self, sql: &str, params: impl Params) -> Result<Locals, Error> {
        let mut stmt = self
            .store
            .connection()
            .prepare(sql)
            .map_err(Error::partial)?;
        let rows = stmt
            .query_map(params, |row| Ok((row.get(0)?, EmailRow::from_row(row))))
            .map_err(Error::partial)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, email) = row.map_err(Error::partial)?;
            out.push(LocalEmail { id, row: email? });
        }
        out.sort_unstable_by_key(|l| l.id);
        Ok(Locals(out))
    }
}

#[derive(Default)]
struct Creates<'g, 't> {
    list: Vec<Create<'g>>,
    matched: Vec<Matched<'g, 't>>,
    ambiguous: u64,
}

struct Failure {
    lead: LocalId,
    error: String,
}

struct Filing {
    mids: Map<String, Value>,
    unmapped: usize,
    absent: Option<(LocalId, usize)>,
}

struct Pending<'r> {
    lead: LocalId,
    cid: ClientId,
    row: &'r EmailRow,
    mids: Map<String, Value>,
    keywords: Map<String, Value>,
    check: ParseCheck,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Attempt {
    First,
    Reupload,
    LastReupload,
}

impl Attempt {
    fn suffix(self) -> &'static str {
        match self {
            Attempt::First => "",
            Attempt::Reupload | Attempt::LastReupload => " after blob re-upload",
        }
    }

    fn upload_verb(self) -> &'static str {
        match self {
            Attempt::First => "blob upload",
            Attempt::Reupload | Attempt::LastReupload => "blob re-upload",
        }
    }
}

struct BlobHint {
    mid: Option<String>,
    len: Option<u64>,
}

impl fmt::Display for BlobHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.mid {
            Some(mid) => write!(f, "message-id <{mid}>")?,
            None => f.write_str("no message-id")?,
        }
        if let Some(len) = self.len {
            write!(f, ", {}", ByteSize(len))?;
        }
        Ok(())
    }
}

struct SizeNote<'e>(&'e JmapError);

impl fmt::Display for SizeNote<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_over_size() {
            f.write_str("; exceeds the target server size limit, so this message is skipped and re-running will not migrate it")?;
        }
        Ok(())
    }
}

struct EmailBatch<'e, 'a, 'r> {
    exporter: &'e Exporter<'a>,
    uploader: Uploader<'a>,
    pool: Option<UploadPool>,
    maps: &'e Maps,
    counts: &'e mut TypeCounts,
    targets: &'e TargetEmails,
    locals: &'r Locals,
    disposal: &'e DisposalMailboxes,
    failures: Vec<Failure>,
    refused: HashSet<LocalId>,
    size: usize,
}

impl<'r> EmailBatch<'_, '_, 'r> {
    fn halve(previous: usize) -> usize {
        (previous / 2).max(1)
    }

    fn hint(&self, row: &EmailRow) -> BlobHint {
        BlobHint {
            mid: EmailIndex::from_json(&row.message_match)
                .mids
                .into_iter()
                .next(),
            len: self.uploader.len(row.blob),
        }
    }

    fn filing(&self, desired: &Desired) -> Filing {
        let mut filing = Filing {
            mids: Map::new(),
            unmapped: 0,
            absent: None,
        };
        for mailbox in &desired.mailboxes {
            match self.maps.target(ObjectType::Mailbox, *mailbox) {
                Some(target) => {
                    filing.mids.insert(target.0, Value::Bool(true));
                }
                None => {
                    filing.unmapped += 1;
                    if self.maps.is_absent(ObjectType::Mailbox, *mailbox) {
                        filing.absent.get_or_insert((*mailbox, 0)).1 += 1;
                    }
                }
            }
        }
        filing
    }

    fn filed_in_archive(&self, group: &Group) -> Result<bool, Error> {
        for local in group.kept().iter().chain(group.left_out()) {
            if let Some(row) = self.locals.row(*local)
                && self.exporter.archive_holds_any(row.mailboxes.as_slice())?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn export_chunk(&mut self, chunk: &[Create<'_>]) -> Result<(), Error> {
        let mut pending: Vec<Pending<'r>> = Vec::with_capacity(chunk.len());
        for create in chunk {
            let lead = create.group.lead();
            let cid = ClientId::email(lead);
            let locals = self.locals;
            let (Some(row), Some(desired)) = (
                locals.row(lead),
                Desired::of(create.group, locals, self.disposal),
            ) else {
                continue;
            };
            let Filing {
                mids,
                unmapped,
                absent,
            } = self.filing(&desired);
            if let Some((mailbox, n)) = absent
                && mids.is_empty()
                && n == unmapped
            {
                let absent = ItemError::Absent(ObjectType::Mailbox, mailbox);
                self.exporter.options.logger.warn(format_args!(
                    "Email/import {cid} ({}) skipped: {absent}",
                    self.hint(row)
                ));
                self.fail(lead, absent.to_string())?;
                continue;
            }
            if mids.is_empty() && !self.filed_in_archive(create.group)? {
                self.exporter.options.logger.warn(format_args!(
                    "Email/import {cid} ({}) skipped: none of its mailboxes is in the archive",
                    self.hint(row)
                ));
                self.counts.skipped += 1;
                self.exporter.refuse(
                    ObjectType::Email,
                    lead,
                    RefusalReason::ArchiveDefect,
                    NO_MAILBOX,
                )?;
                continue;
            }
            if mids.is_empty() {
                self.exporter.options.logger.warn(format_args!(
                    "Email/import {cid} ({}) skipped: mailbox not on target",
                    self.hint(row)
                ));
                self.fail(lead, "mailbox not on target".into())?;
                continue;
            }
            if unmapped > 0 {
                self.exporter.options.logger.warn(format_args!(
                    "Email/import {cid} ({}): {unmapped} of its mailboxes are not on the target; filed in the others",
                    self.hint(row)
                ));
            }
            pending.push(Pending {
                lead,
                cid,
                row,
                mids,
                keywords: desired.keywords,
                check: create.check,
            });
        }
        let mut size = pending.len();
        let mut retry = self.import(pending, Attempt::First)?;
        if !retry.is_empty() {
            self.size = EmailBatch::halve(self.size);
        }
        while !retry.is_empty() {
            size = EmailBatch::halve(size);
            let attempt = if size == 1 {
                Attempt::LastReupload
            } else {
                Attempt::Reupload
            };
            for p in &retry {
                self.uploader.invalidate(p.row.blob);
            }
            let mut again = Vec::new();
            while !retry.is_empty() {
                let tail = retry.split_off(size.min(retry.len()));
                let head = mem::replace(&mut retry, tail);
                again.extend(self.import(head, attempt)?);
            }
            retry = again;
        }
        Ok(())
    }

    fn import(
        &mut self,
        pending: Vec<Pending<'r>>,
        attempt: Attempt,
    ) -> Result<Vec<Pending<'r>>, Error> {
        let logger = &self.exporter.options.logger;
        let mut failed = self.upload(&pending);
        self.exporter.options.cancel.check()?;
        let on_target = match attempt {
            Attempt::First => self.parsed_on_target(&pending, &failed)?,
            Attempt::Reupload | Attempt::LastReupload => HashSet::new(),
        };
        let mut ready: Vec<(Pending<'r>, String)> = Vec::with_capacity(pending.len());
        for p in pending {
            let blob = match failed.remove(&p.row.blob) {
                Some(e) => Err(e),
                None => self
                    .uploader
                    .cached(p.row.blob)
                    .map(|b| b.0.clone())
                    .ok_or_else(|| JmapError::malformed("blob upload did not complete")),
            };
            let blob = match blob {
                Ok(b) => b,
                Err(e) => {
                    logger.warn(format_args!(
                        "Email/import {} ({}) {} failed: {e}{}",
                        p.cid,
                        self.hint(p.row),
                        attempt.upload_verb(),
                        SizeNote(&e)
                    ));
                    self.failed(p.lead, &e)?;
                    continue;
                }
            };
            if on_target.contains(&blob) {
                self.counts.skipped += 1;
                self.exporter
                    .forget_refusal(ObjectType::Email, p.lead, &mut self.refused)?;
                continue;
            }
            if self.exporter.is_dry_run() {
                self.counts.created += 1;
                if let Some(collector) = self.exporter.collector {
                    collector.unmatched(ObjectType::Email, p.lead);
                }
                continue;
            }
            ready.push((p, blob));
        }
        if ready.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = Vec::with_capacity(ready.len());
        if let Err(e) = self.exporter.send_import(&ready, &mut results) {
            let mapped = Error::from(e);
            if mapped.aborts_run() {
                return Err(mapped);
            }
            for (p, _) in ready.iter().skip(results.len()) {
                logger.warn(format_args!(
                    "Email/import {} ({}) send failed{}: {mapped}",
                    p.cid,
                    self.hint(p.row),
                    attempt.suffix()
                ));
                self.fail(p.lead, mapped.to_string())?;
            }
            ready.truncate(results.len());
        }

        let mut retry = Vec::new();
        for ((p, _), res) in ready.into_iter().zip(results) {
            match res {
                Ok(SingleImport::Created) => {
                    self.counts.created += 1;
                    self.exporter
                        .forget_refusal(ObjectType::Email, p.lead, &mut self.refused)?;
                }
                Ok(SingleImport::Skipped) => {
                    self.counts.skipped += 1;
                    self.exporter
                        .forget_refusal(ObjectType::Email, p.lead, &mut self.refused)?;
                }
                Ok(SingleImport::NotCreated { error_type, .. })
                    if attempt != Attempt::LastReupload && error_type == "blobNotFound" =>
                {
                    retry.push(p);
                }
                Ok(SingleImport::NotCreated { error_type, detail }) => {
                    logger.warn(format_args!(
                        "Email/import {} ({}) failed{}: {detail}",
                        p.cid,
                        self.hint(p.row),
                        attempt.suffix()
                    ));
                    if error_type == SET_TOO_LARGE {
                        self.counts.skipped += 1;
                        self.exporter.refuse(
                            ObjectType::Email,
                            p.lead,
                            RefusalReason::OverSize,
                            &detail,
                        )?;
                    } else {
                        self.fail(p.lead, detail)?;
                    }
                }
                Err(e) => {
                    logger.warn(format_args!(
                        "Email/import {} ({}) send failed{}: {e}{}",
                        p.cid,
                        self.hint(p.row),
                        attempt.suffix(),
                        SizeNote(&e)
                    ));
                    self.failed(p.lead, &e)?;
                }
            }
        }
        Ok(retry)
    }

    fn failed(&mut self, lead: LocalId, error: &JmapError) -> Result<(), Error> {
        if error.is_over_size() {
            self.counts.skipped += 1;
            return self.exporter.refuse(
                ObjectType::Email,
                lead,
                RefusalReason::OverSize,
                &error.to_string(),
            );
        }
        self.fail(lead, error.to_string())
    }

    fn fail(&mut self, lead: LocalId, error: String) -> Result<(), Error> {
        self.counts.failed += 1;
        self.failures.push(Failure { lead, error });
        if let Some(collector) = self.exporter.collector {
            collector.failed(ObjectType::Email, lead);
        }
        if self.exporter.export_mode.is_create_only() {
            return Ok(());
        }
        self.exporter
            .forget_refusal(ObjectType::Email, lead, &mut self.refused)
    }

    fn parsed_on_target(
        &self,
        pending: &[Pending<'_>],
        failed: &HashMap<BlobId, JmapError>,
    ) -> Result<HashSet<String>, Error> {
        let mut found = HashSet::new();
        if self.exporter.is_dry_run() || self.targets.is_empty() {
            return Ok(found);
        }
        let account = self.exporter.account;
        let blobs: Vec<&str> = pending
            .iter()
            .filter(|p| p.check == ParseCheck::Check && !failed.contains_key(&p.row.blob))
            .filter_map(|p| self.uploader.cached(p.row.blob))
            .map(|b| b.0.as_str())
            .collect();
        let calls = usize::try_from(account.limits().max_calls_in_request.max(1)).unwrap_or(1);
        for group in blobs.chunks(EMAIL_PARSE_MAX_ITEMS.saturating_mul(calls)) {
            let mut req = Request::new();
            for (n, chunk) in group.chunks(EMAIL_PARSE_MAX_ITEMS).enumerate() {
                req.call(
                    "Email/parse",
                    json!({
                        "accountId": account.account_id(),
                        "blobIds": chunk,
                        "properties": EMAIL_KEY_PROPERTIES,
                    }),
                    format!("p{n}"),
                );
            }
            let resp = match account.send(&req) {
                Ok(resp) => resp,
                Err(e) => {
                    let mapped = Error::from(e);
                    if mapped.aborts_run() {
                        return Err(mapped);
                    }
                    self.exporter.options.logger.warn(format_args!(
                        "Email/parse failed, importing without a target duplicate check: {mapped}"
                    ));
                    return Ok(found);
                }
            };
            for mr in &resp.method_responses {
                if let Err(e) = mr.check_error() {
                    self.exporter.options.logger.warn(format_args!(
                        "Email/parse failed, importing without a target duplicate check: {e}"
                    ));
                    continue;
                }
                let Some(parsed) = mr.args.get("parsed").and_then(Value::as_object) else {
                    continue;
                };
                found.extend(
                    parsed
                        .iter()
                        .filter(|(_, email)| {
                            self.targets.contains(&EmailIndex::from_target(email).key())
                        })
                        .map(|(blob, _)| blob.clone()),
                );
            }
        }
        Ok(found)
    }

    fn upload(&mut self, pending: &[Pending<'_>]) -> HashMap<BlobId, JmapError> {
        let Some(pool) = &self.pool else {
            let mut failed = HashMap::new();
            for p in pending {
                if let Err(e) = self.uploader.upload(p.row.blob, EMAIL_MIME) {
                    failed.insert(p.row.blob, e);
                }
            }
            return failed;
        };
        let mut seen: HashSet<BlobId> = HashSet::with_capacity(pending.len());
        let mut queue: Vec<BlobId> = Vec::with_capacity(pending.len());
        for p in pending {
            let blob = p.row.blob;
            if self.uploader.cached(blob).is_none() && seen.insert(blob) {
                queue.push(blob);
            }
        }
        pool.upload(&mut self.uploader, &queue)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/export/email/tests.rs"]
mod tests;
