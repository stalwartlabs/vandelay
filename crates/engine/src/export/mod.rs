/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod blobpool;
mod email;
mod flat;
mod keyed;
mod mail_rule;
mod mark;
mod prune;
mod run;
mod sieve;
mod sieve_map;
mod target;
mod tree;
mod uidtype;
mod uploader;
mod vacation;
mod verify;

use std::collections::HashMap;

use time::OffsetDateTime;

use crate::archive::state::export::ExportTarget;
use crate::archive::{Archive, Store};
use crate::error::Error;
use crate::jmap::connect::{ConnectConfig, JmapAccount};
use crate::jmap::http::JmapClient;
use crate::jmap::wire::calendar_event::CalendarEvent;
use crate::logging::Initial;
use crate::sync::{NotCopied, RunMode, RunOptions, RunOutcome, TypeCounts};
use crate::types::{ObjectType, ObjectTypes};

use self::run::{Destroy, ExportRun, RunState};
use self::target::Maps;
use self::verify::Collector;

pub use self::verify::{
    ActiveScript, CompareStatus, SettingsFacts, TypeCompare, VacationFacts, Verify, VerifyOutcome,
};

const EXPORT_ORDER: [ObjectType; 10] = [
    ObjectType::Mailbox,
    ObjectType::AddressBook,
    ObjectType::Calendar,
    ObjectType::FileNode,
    ObjectType::Identity,
    ObjectType::SieveScript,
    ObjectType::MailRule,
    ObjectType::Email,
    ObjectType::ContactCard,
    ObjectType::CalendarEvent,
];

const NEVER_PRUNED: [ObjectType; 2] = [ObjectType::Identity, ObjectType::Email];

const SETTINGS: [ObjectType; 3] = [
    ObjectType::Identity,
    ObjectType::SieveScript,
    ObjectType::MailRule,
];

pub struct Export {
    pub connect: ConnectConfig,
    pub objects: Option<ObjectTypes>,
    pub prune: Prune,
    pub confirm: Confirm,
    pub mode: ExportMode,
    pub vacation: VacationSelect,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VacationSelect {
    #[default]
    WithSieve,
    On,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportMode {
    Full { update_matched: UpdateMatched },
    CreateOnly { received_after: OffsetDateTime },
}

impl Default for ExportMode {
    fn default() -> ExportMode {
        ExportMode::Full {
            update_matched: UpdateMatched::Keep,
        }
    }
}

impl ExportMode {
    fn is_create_only(&self) -> bool {
        matches!(self, ExportMode::CreateOnly { .. })
    }

    fn is_full(&self) -> bool {
        matches!(self, ExportMode::Full { .. })
    }

    fn exports(&self, ty: ObjectType) -> bool {
        match self {
            ExportMode::Full { .. } => true,
            ExportMode::CreateOnly { .. } => !SETTINGS.contains(&ty),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UpdateMatched {
    #[default]
    Keep,
    Keywords,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prune {
    Keep,
    Destroy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    Ask,
    Assume,
    Unavailable,
}

pub enum ExportOutcome {
    Done(RunOutcome),
    PrunePending(Box<PrunePlan>),
}

pub struct PrunePlan {
    export: Export,
    options: RunOptions,
    archive: Archive,
    account: JmapAccount,
    state: RunState,
}

impl Export {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        match self.start(options) {
            ExportOutcome::Done(outcome) => outcome,
            ExportOutcome::PrunePending(plan) => match plan.export.confirm {
                _ if plan.is_dry_run() => plan.confirm(),
                Confirm::Assume => plan.confirm(),
                Confirm::Ask | Confirm::Unavailable => plan.abandon(Error::PruneUnconfirmed),
            },
        }
    }

    pub fn start(self, options: RunOptions) -> ExportOutcome {
        if !self.mode.is_full() && self.prune == Prune::Destroy {
            return ExportOutcome::Done(RunOutcome::failed(Error::Usage(
                "--prune cannot be combined with a create-only export".into(),
            )));
        }
        if self.prune == Prune::Destroy
            && self.confirm == Confirm::Unavailable
            && options.mode == RunMode::Apply
        {
            return ExportOutcome::Done(RunOutcome::failed(Error::PruneUnconfirmed));
        }
        let client = JmapClient::new(self.connect.auth.clone(), options.client_options());
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return ExportOutcome::Done(RunOutcome::failed(Error::from(e))),
        };
        let account = match JmapAccount::connect(client, &self.connect) {
            Ok(account) => account,
            Err(e) => return ExportOutcome::Done(RunOutcome::failed(e)),
        };
        let target = ExportTarget::of(&account);
        let exporter = Exporter::new(&archive, &account, &options, &target, &self.mode);
        let mut run = ExportRun::new(&exporter, &self);
        let result = run.create_phase().and_then(|()| options.cancel.check());
        if result.is_ok() && run.has_prune_candidates() {
            let state = run.into_state();
            return ExportOutcome::PrunePending(Box::new(PrunePlan {
                export: self,
                options,
                archive,
                account,
                state,
            }));
        }
        let result = result.and_then(|()| run.finish_phase(Destroy::Nothing));
        ExportOutcome::Done(run.outcome(result))
    }

    fn selects(&self, ty: ObjectType) -> bool {
        self.objects.as_ref().is_none_or(|s| s.contains(&ty))
    }

    fn selects_vacation(&self) -> bool {
        match self.vacation {
            VacationSelect::WithSieve => self.selects(ObjectType::SieveScript),
            VacationSelect::On => true,
            VacationSelect::Off => false,
        }
    }
}

#[derive(Default)]
struct Plan {
    prune_candidates: Vec<String>,
    active_sieve_target: Option<String>,
    rule_names: HashMap<String, String>,
    not_copied: Vec<NotCopied>,
}

impl Plan {
    fn prune(prune_candidates: Vec<String>) -> Plan {
        Plan {
            prune_candidates,
            ..Plan::default()
        }
    }
}

impl PrunePlan {
    pub fn candidates(&self) -> impl Iterator<Item = (ObjectType, &[String])> {
        self.state.candidates()
    }

    pub fn is_dry_run(&self) -> bool {
        self.options.mode == RunMode::DryRun
    }

    pub fn confirm(self) -> RunOutcome {
        self.finish(Ok(Destroy::Planned))
    }

    pub fn abandon(self, error: Error) -> RunOutcome {
        self.finish(Err(error))
    }

    fn finish(self, decision: Result<Destroy, Error>) -> RunOutcome {
        let PrunePlan {
            export,
            options,
            archive,
            account,
            state,
        } = self;
        let target = ExportTarget::of(&account);
        let exporter = Exporter::new(&archive, &account, &options, &target, &export.mode);
        let mut run = ExportRun::resume(&exporter, &export, state);
        let result = decision.and_then(|destroy| run.finish_phase(destroy));
        run.outcome(result)
    }
}

#[derive(Clone, Copy)]
struct Exporter<'a> {
    store: Store<'a>,
    account: &'a JmapAccount,
    options: &'a RunOptions,
    target: &'a ExportTarget,
    export_mode: &'a ExportMode,
    mode: RunMode,
    threads: usize,
    collector: Option<&'a Collector>,
}

impl ExportTarget {
    fn of(account: &JmapAccount) -> ExportTarget {
        ExportTarget::new(&account.session().api_url, account.account_id())
    }
}

impl<'a> Exporter<'a> {
    fn new(
        archive: &'a Archive,
        account: &'a JmapAccount,
        options: &'a RunOptions,
        target: &'a ExportTarget,
        export_mode: &'a ExportMode,
    ) -> Self {
        Exporter {
            store: archive.store(),
            account,
            options,
            target,
            export_mode,
            mode: options.mode,
            threads: options.threads,
            collector: None,
        }
    }

    fn checkpoint(&self) -> Result<(), Error> {
        self.options.checkpoint(self.store.connection())
    }

    fn is_dry_run(&self) -> bool {
        self.mode == RunMode::DryRun
    }

    fn has_rows(&self, ty: ObjectType) -> bool {
        let events = ty == ObjectType::CalendarEvent;
        let sql = if events {
            format!("SELECT EXISTS({})", CalendarEvent::SELECT)
        } else {
            format!("SELECT EXISTS(SELECT 1 FROM {})", ty.table())
        };
        self.store
            .connection()
            .query_row(&sql, [], |r| r.get::<_, i64>(0))
            .map(|n| n != 0)
            .unwrap_or(events)
    }

    fn work_list(&self, config: &Export) -> Vec<ObjectType> {
        let participant = ObjectType::ParticipantIdentity;
        if config.selects(participant) && self.has_rows(participant) {
            self.options.logger.info(format_args!(
                "{} are not exported; the target creates them from the account's addresses",
                participant.label()
            ));
        }
        EXPORT_ORDER
            .into_iter()
            .filter(|ty| config.selects(*ty))
            .filter(|ty| config.mode.exports(*ty))
            .filter(|ty| self.has_rows(*ty))
            .filter(|ty| {
                let supported = self.account.supports(*ty);
                if !supported {
                    self.options.logger.warn(format_args!(
                        "the target does not support {}; skipping them",
                        Initial::Lower(ty.label())
                    ));
                }
                supported
            })
            .collect()
    }

    fn reconcile(
        &self,
        ty: ObjectType,
        maps: &mut Maps,
        counts: &mut TypeCounts,
    ) -> Result<Plan, Error> {
        match ty {
            ObjectType::Mailbox | ObjectType::FileNode => self.reconcile_tree(ty, maps, counts),
            ObjectType::AddressBook | ObjectType::Calendar => self.reconcile_flat(ty, maps, counts),
            ObjectType::Identity => self.reconcile_identities(counts),
            ObjectType::ParticipantIdentity => Ok(Plan::default()),
            ObjectType::MailRule => self.reconcile_mail_rules(maps, counts),
            ObjectType::SieveScript => self.reconcile_sieve(maps, counts),
            ObjectType::ContactCard | ObjectType::CalendarEvent => {
                self.reconcile_uid_type(ty, maps, counts)
            }
            ObjectType::Email => self.reconcile_emails(maps, counts),
        }
    }
}
