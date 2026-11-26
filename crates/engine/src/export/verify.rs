/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::mem;

use serde_json::Value;

use super::sieve::{IS_ACTIVE, SIEVE_MEDIA_TYPE};
use super::sieve_map::reserved_renames;
use super::target::{Maps, TargetJson};
use super::{
    Confirm, EXPORT_ORDER, Export, ExportMode, Exporter, NEVER_PRUNED, Prune, VacationSelect,
};
use crate::archive::state::export::{ExportState, ExportTarget, RetryKind};
use crate::archive::{Archive, LocalId};
use crate::error::Error;
use crate::jmap::connect::{ConnectConfig, JmapAccount};
use crate::jmap::http::JmapClient;
use crate::jmap::request::URN_VACATION_RESPONSE;
use crate::jmap::wire::common::JmapId;
use crate::jmap::wire::vacation_response::{TYPE_NAME as VACATION_TYPE, VacationResponse};
use crate::logging::Initial;
use crate::sieve::rewrite::script_refs;
use crate::sync::{RunMode, RunOptions, TypeCounts};
use crate::types::{ObjectType, ObjectTypes};

pub struct Verify {
    pub connect: ConnectConfig,
    pub objects: Option<ObjectTypes>,
    pub vacation: VacationSelect,
}

#[derive(Debug, Default)]
pub struct VerifyOutcome {
    pub types: Vec<TypeCompare>,
    pub settings: SettingsFacts,
    pub error: Option<Error>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SettingsFacts {
    pub sieve: Option<ActiveScript>,
    pub vacation: Option<VacationFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveScript {
    Missing,
    Other(Box<str>),
    Unreadable(Box<str>),
    Read {
        includes_managed: bool,
        unknown_mailbox_ids: Box<[Box<str>]>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacationFacts {
    pub target_set: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeCompare {
    pub ty: ObjectType,
    pub status: CompareStatus,
    pub archive: u64,
    pub target: u64,
    pub extra: Option<u64>,
    pub missing: Vec<LocalId>,
    pub refused: u64,
    pub retry_create: u64,
    pub retry_update: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareStatus {
    Compared,
    Unsupported,
    Failed(String),
}

const TYPES: usize = ObjectType::ALL.len();

#[derive(Default)]
pub(super) struct Collector {
    unmatched: RefCell<[Vec<LocalId>; TYPES]>,
    listed: [Cell<u64>; TYPES],
    failed: [Cell<u64>; TYPES],
    unsupported: [Cell<bool>; TYPES],
}

impl Collector {
    pub(super) fn unmatched(&self, ty: ObjectType, local: LocalId) {
        self.unmatched.borrow_mut()[ty.index()].push(local);
    }

    pub(super) fn failed(&self, ty: ObjectType, local: LocalId) {
        let failed = &self.failed[ty.index()];
        failed.set(failed.get() + 1);
        self.unmatched(ty, local);
    }

    pub(super) fn unsupported(&self, ty: ObjectType) {
        self.unsupported[ty.index()].set(true);
    }

    pub(super) fn listed(&self, ty: ObjectType, count: usize) {
        self.listed[ty.index()].set(count as u64);
    }

    fn take_unmatched(&self, ty: ObjectType) -> Vec<LocalId> {
        mem::take(&mut self.unmatched.borrow_mut()[ty.index()])
    }

    fn listed_count(&self, ty: ObjectType) -> u64 {
        self.listed[ty.index()].get()
    }

    fn failed_count(&self, ty: ObjectType) -> u64 {
        self.failed[ty.index()].get()
    }

    fn is_unsupported(&self, ty: ObjectType) -> bool {
        self.unsupported[ty.index()].get()
    }
}

impl Verify {
    pub fn run(self, mut options: RunOptions) -> VerifyOutcome {
        options.mode = RunMode::DryRun;
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return VerifyOutcome::failed(Error::from(e)),
        };
        let client = JmapClient::new(self.connect.auth.clone(), options.client_options());
        let account = match JmapAccount::connect(client, &self.connect) {
            Ok(account) => account,
            Err(e) => return VerifyOutcome::failed(e),
        };
        let config = Export {
            connect: self.connect,
            objects: self.objects,
            prune: Prune::Keep,
            confirm: Confirm::Assume,
            mode: ExportMode::default(),
            vacation: self.vacation,
        };
        let target = ExportTarget::of(&account);
        let collector = Collector::default();
        let exporter = Exporter {
            collector: Some(&collector),
            ..Exporter::new(&archive, &account, &options, &target, &config.mode)
        };
        let mut outcome = VerifyOutcome::default();
        if let Err(e) = exporter.compare(&config, &collector, &mut outcome.types) {
            outcome.error = Some(e);
        } else if let Err(e) = options.cancel.check() {
            outcome.error = Some(e);
        } else {
            match exporter.settings(&config) {
                Ok(settings) => outcome.settings = settings,
                Err(e) => outcome.error = Some(e),
            }
        }
        outcome
    }
}

impl VerifyOutcome {
    fn failed(error: Error) -> VerifyOutcome {
        VerifyOutcome {
            error: Some(error),
            ..VerifyOutcome::default()
        }
    }
}

impl Exporter<'_> {
    fn settings(&self, config: &Export) -> Result<SettingsFacts, Error> {
        let vacation_supported = self
            .account
            .session()
            .may_support(self.account.account_id(), URN_VACATION_RESPONSE);
        let vacation = if vacation_supported && config.selects_vacation() {
            self.settings_fact(self.vacation_facts())?
        } else {
            None
        };
        let sieve = if config.selects(ObjectType::SieveScript)
            && self.account.supports(ObjectType::SieveScript)
        {
            self.settings_fact(self.active_script(vacation_supported))?
        } else {
            None
        };
        Ok(SettingsFacts { sieve, vacation })
    }

    fn settings_fact<T>(&self, read: Result<Option<T>, Error>) -> Result<Option<T>, Error> {
        match read {
            Err(e) if !e.aborts_run() => {
                self.options
                    .logger
                    .warn(format_args!("verify: a settings check was not made: {e}"));
                Ok(None)
            }
            read => read,
        }
    }

    fn vacation_facts(&self) -> Result<Option<VacationFacts>, Error> {
        let Some(stored) = self.store.vacation().load().map_err(Error::partial)? else {
            return Ok(None);
        };
        if VacationResponse::from(stored).is_unset() {
            return Ok(None);
        }
        let target = self.account.get_all::<VacationResponse>(VACATION_TYPE)?;
        Ok(Some(VacationFacts {
            target_set: target.list.first().is_some_and(|found| !found.is_unset()),
        }))
    }

    fn active_script(&self, vacation_supported: bool) -> Result<Option<ActiveScript>, Error> {
        let mut locals = self.sieve_locals()?;
        if vacation_supported && self.store.vacation().exists().map_err(Error::partial)? {
            locals.retain(|(_, row)| {
                !row.name
                    .as_deref()
                    .is_some_and(VacationResponse::is_reserved_script_name)
            });
        }
        let Some(local) = locals
            .iter()
            .find(|(_, row)| row.is_active)
            .and_then(|(_, row)| row.name.as_deref())
        else {
            return Ok(None);
        };
        let renames = reserved_renames(&locals);
        let exported = renames
            .iter()
            .find(|(from, _)| **from == *local)
            .map_or(local, |(_, to)| to);
        let scripts = self
            .account
            .get_all::<Value>(ObjectType::SieveScript.jmap_name())?
            .list;
        let Some(active) = scripts
            .iter()
            .map(TargetJson)
            .find(|script| script.flag(IS_ACTIVE) == Some(true))
        else {
            return Ok(Some(ActiveScript::Missing));
        };
        let name = active.text("name").unwrap_or_default();
        if name != exported {
            return Ok(Some(ActiveScript::Other(name.into())));
        }
        let Some(blob) = active.text("blobId") else {
            return Ok(Some(ActiveScript::Unreadable(name.into())));
        };
        let refs = match self
            .account
            .download(blob, SIEVE_MEDIA_TYPE, name)
            .map_err(Error::from)
        {
            Ok(bytes) => script_refs(&bytes),
            Err(e) if e.aborts_run() => return Err(e),
            Err(_) => None,
        };
        let Some(refs) = refs else {
            return Ok(Some(ActiveScript::Unreadable(name.into())));
        };
        let mut unknown = refs.mailbox_ids;
        if !unknown.is_empty() {
            unknown.sort_unstable();
            unknown.dedup();
            let ids: Vec<JmapId> = unknown.iter().map(|id| JmapId(id.to_string())).collect();
            let found = self
                .account
                .get::<Value>(ObjectType::Mailbox.jmap_name(), &ids, Some(&[]))?
                .list;
            let known: HashSet<&str> = found
                .iter()
                .filter_map(|mailbox| TargetJson(mailbox).id())
                .collect();
            unknown.retain(|id| !known.contains(&**id));
        }
        Ok(Some(ActiveScript::Read {
            includes_managed: refs.includes_managed,
            unknown_mailbox_ids: unknown.into_boxed_slice(),
        }))
    }
}

impl Exporter<'_> {
    fn compare(
        &self,
        config: &Export,
        collector: &Collector,
        out: &mut Vec<TypeCompare>,
    ) -> Result<(), Error> {
        let work = self.work_list(config);
        let state = self.store.export_state(self.target);
        let mut maps = Maps::default();
        for ty in EXPORT_ORDER.into_iter().filter(|ty| config.selects(*ty)) {
            let archive = self.store.count(ty).map_err(Error::partial)?;
            if !work.contains(&ty) {
                if archive > 0 && !self.account.supports(ty) {
                    out.push(TypeCompare::new(ty, CompareStatus::Unsupported, archive));
                }
                continue;
            }
            self.checkpoint()?;
            let mut counts = TypeCounts::default();
            let compare = match self.reconcile(ty, &mut maps, &mut counts) {
                Ok(_) if collector.is_unsupported(ty) => {
                    TypeCompare::new(ty, CompareStatus::Unsupported, archive)
                }
                Ok(_) if counts.failed > collector.failed_count(ty) => TypeCompare::new(
                    ty,
                    CompareStatus::Failed(format!(
                        "{} {} could not be checked: their dry run failed (see the warnings); they may still be on the target",
                        counts.failed - collector.failed_count(ty),
                        Initial::Lower(ty.label())
                    )),
                    archive,
                ),
                Ok(plan) => {
                    let mut compare = TypeCompare::new(ty, CompareStatus::Compared, archive);
                    compare.extra =
                        (!NEVER_PRUNED.contains(&ty)).then_some(plan.prune_candidates.len() as u64);
                    compare.target = collector.listed_count(ty);
                    compare.settle(state, collector.take_unmatched(ty))?;
                    compare
                }
                Err(e) if e.aborts_run() => return Err(e),
                Err(e) => TypeCompare::new(ty, CompareStatus::Failed(e.to_string()), archive),
            };
            out.push(compare);
        }
        Ok(())
    }
}

impl TypeCompare {
    fn new(ty: ObjectType, status: CompareStatus, archive: u64) -> TypeCompare {
        TypeCompare {
            ty,
            status,
            archive,
            target: 0,
            extra: None,
            missing: Vec::new(),
            refused: 0,
            retry_create: 0,
            retry_update: 0,
        }
    }

    fn settle(&mut self, state: ExportState<'_>, unmatched: Vec<LocalId>) -> Result<(), Error> {
        let ty = self.ty;
        let mut excused: HashSet<LocalId> = HashSet::new();
        for retry in state.retries(ty).map_err(Error::partial)? {
            match retry.kind {
                RetryKind::Create => {
                    self.retry_create += 1;
                    excused.insert(retry.local);
                }
                RetryKind::Update => self.retry_update += 1,
            }
        }
        self.missing = unmatched;
        self.missing.sort_unstable();
        self.missing.dedup();
        for refusal in state.refusals(ty).map_err(Error::partial)? {
            if self.missing.binary_search(&refusal.local).is_ok() && excused.insert(refusal.local) {
                self.refused += 1;
            }
        }
        self.missing.retain(|local| !excused.contains(local));
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/export/verify/tests.rs"]
mod tests;
