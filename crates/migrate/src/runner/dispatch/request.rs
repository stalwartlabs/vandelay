/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{Display, Write};
use std::sync::Arc;

use rusqlite::Transaction;
use time::OffsetDateTime;
use vandelay_engine::logging::LogLevel;

use crate::flow::api::{
    AccountRef, ActionChoice, ActionOn, Actor, ApiError, ApiErrorKind, Confirmation, OverrideEdit,
    Request, Response,
};
use crate::flow::event::ApiEvent;
use crate::flow::id::{ActionId, TableId};
use crate::flow::msg::{Arg, Msg};
use crate::flow::ops::address::{self, Lookup};
use crate::flow::table::{SelectionRef, TableQuery};
use crate::jobs::AccountId;
use crate::plan::Plan;
use crate::preflight::SampleSize;
use crate::project::ProjectError;
use crate::project::atomic::Staged;
use crate::project::binding::{Identities, follow_mode};
use crate::project::draft::unmapped_login_forms;
use crate::runner::state::RunnerState;
use crate::scheduler::{
    Accounts, ActionError, Applied, Command, Initiator, Refusals, Retargeted, retarget,
};
use crate::state::page::{self, PageError};

use super::asks::Provided;
use super::{Dispatcher, LoadedPlan, STOPPING};

const BULK_ACCOUNT_EVENTS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Publish {
    PerAccount,
    Resync,
}

fn listed(list: &mut String, entry: &str) {
    let separator = if list.is_empty() { "" } else { ", " };
    let _ = write!(list, "{separator}{entry}");
}

const NO_PROMPT: &str = "no prompt is pending for this secret";
const ANSWER_PLAN_CHANGED: &str = "plan.toml changed: reload or discard, then run again";
const PLAN_CHANGED: &str =
    "plan.toml changed on disk; reload or discard the change before editing the plan";

impl Dispatcher {
    pub(super) fn handle(&mut self, actor: Actor, request: Request) -> Response {
        let changes = match &request {
            Request::Action { action, .. } => *action != ActionId::Stop,
            Request::ReloadPlan
            | Request::DiscardPlanChanges
            | Request::Unlock { .. }
            | Request::Edit { .. }
            | Request::Override { .. }
            | Request::Select { .. } => true,
            _ => false,
        };
        if changes {
            match self.finished() {
                Ok(false) => {}
                Ok(true) => return Response::from(ApiError::from(&ProjectError::Finished)),
                Err(error) => return Response::project_error(&error),
            }
        }
        match request {
            Request::Action {
                action,
                on,
                choice,
                confirm,
            } => self.action(Initiator::Operator(actor), action, on, choice, confirm),
            Request::ReloadPlan => self.reload_plan(),
            Request::DiscardPlanChanges => self.discard_plan_changes(),
            Request::ProvideSecret { prompt, key, value } => {
                match self.provide_secret(prompt, &key, &value) {
                    Ok(Provided::Answered) => Response::Done {
                        warnings: Box::default(),
                    },
                    Ok(Provided::NotAsked) => Response::refused(&NO_PROMPT),
                    Ok(Provided::PlanChanged) => Response::refused(&ANSWER_PLAN_CHANGED),
                    Err(error) => Response::project_error(&error),
                }
            }
            Request::Unlock { .. } => Response::Done {
                warnings: Box::default(),
            },
            Request::Step { step } => self.step(&actor, step),
            Request::Edit { step, edits } => self.edit(actor, step, edits),
            Request::Query { table, query } => self.query(table, &query),
            Request::Override { account, edits } => self.override_account(&account, &edits),
            Request::Account { id } => self.account(&id),
            Request::AccountLog { id, after } => self.account_log(&id, after),
            Request::Select { table, by } => self.select(Initiator::Operator(actor), table, by),
            Request::Report { format } => self.report(&actor, format),
            Request::Download {
                kind,
                base_dn,
                temp_passwords,
                passphrase,
            } => self.download(
                &actor,
                kind,
                base_dn.as_deref(),
                temp_passwords,
                passphrase.as_ref(),
            ),
            Request::Detect { .. } => Response::error(ApiErrorKind::Busy, Msg::ErrorBusy, None),
            _ => Response::usage(&"this request is not served by the project runner"),
        }
    }

    pub(super) fn action(
        &mut self,
        by: Initiator,
        action: ActionId,
        on: ActionOn,
        choice: ActionChoice,
        confirm: Option<Confirmation>,
    ) -> Response {
        match action {
            ActionId::Stop => match self.stop() {
                Ok(()) => Response::Done {
                    warnings: Box::default(),
                },
                Err(error) => Response::project_error(&error),
            },
            ActionId::Preflight => match (on, choice) {
                (ActionOn::Project, ActionChoice::None) => {
                    self.start_preflight(SampleSize::DEFAULT)
                }
                (ActionOn::Project, ActionChoice::Sample(sample)) => self.start_preflight(sample),
                _ => Response::from(ApiError::from(&ActionError::Mismatch(action))),
            },
            _ if self.status.is_stopping() => Response::refused(&STOPPING),
            _ if matches!(on, ActionOn::Accounts(SelectionRef::Selection(_)))
                && !action.takes_default_selection() =>
            {
                Response::usage(&format_args!("{} needs --accounts or --all", action.cli()))
            }
            _ => {
                let accounts = match &on {
                    ActionOn::Accounts(selection) => match self.accounts(selection) {
                        Ok(accounts) if accounts.is_empty() => {
                            return Response::Accepted {
                                tasks: Vec::new(),
                                accounts: Box::default(),
                            };
                        }
                        Ok(accounts) => accounts,
                        Err(response) => return response,
                    },
                    ActionOn::Project | ActionOn::Domain(_) => Accounts::default(),
                };
                let domain = matches!(on, ActionOn::Domain(_));
                let command = match Command::parse(action, on, choice, accounts) {
                    Ok(command) => command,
                    Err(error) => return Response::from(error),
                };
                let publish = if domain || command.runs_selection_stage() {
                    Publish::Resync
                } else {
                    Publish::PerAccount
                };
                match self
                    .scheduler
                    .action(command, by, confirm, self.plan.admission(&self.dir))
                {
                    Ok(applied) => {
                        applied.warnings.iter().for_each(|text| {
                            self.warning((*text).into());
                        });
                        match self.publish_applied(&applied, publish) {
                            Ok(()) => Response::Accepted {
                                tasks: applied.tasks,
                                accounts: applied.accounts,
                            },
                            Err(error) => Response::project_error(&error),
                        }
                    }
                    Err(error) => Response::from(error),
                }
            }
        }
    }

    pub(super) fn publish_applied(
        &mut self,
        applied: &Applied,
        publish: Publish,
    ) -> Result<(), ProjectError> {
        self.publish_accounts(&applied.followed, Publish::PerAccount)?;
        self.publish_accounts(&applied.accounts, publish)
    }

    pub(super) fn publish_accounts(
        &mut self,
        ids: &[AccountId],
        publish: Publish,
    ) -> Result<(), ProjectError> {
        if publish == Publish::PerAccount && ids.len() <= BULK_ACCOUNT_EVENTS {
            return ids.iter().try_for_each(|id| self.publish_account(*id));
        }
        ids.iter().for_each(|id| self.views.forget(*id));
        self.stop_held()?;
        self.hub.publish(|seq| ApiEvent::Resync { seq });
        Ok(())
    }

    pub(super) fn accounts(&self, selection: &SelectionRef) -> Result<Accounts, Response> {
        match selection {
            SelectionRef::Accounts(ids) => Ok(Accounts::from(&**ids)),
            SelectionRef::All => Ok(Accounts::All),
            SelectionRef::Selection(TableId::Accounts) => Ok(Accounts::Open),
            SelectionRef::Addresses(addresses) => {
                self.addressed_accounts(addresses).map(Accounts::from)
            }
            SelectionRef::Selection(_) => Err(Response::usage(
                &"only the accounts table has a default selection; name the accounts with --accounts or --all",
            )),
        }
    }

    fn addressed_accounts(&self, addresses: &[Box<str>]) -> Result<Vec<AccountId>, Response> {
        if addresses.is_empty() {
            return Err(Response::usage(&"no account address was given"));
        }
        let mut ids = Vec::with_capacity(addresses.len());
        let mut invalid = String::new();
        let mut unknown = String::new();
        let mut ambiguous = String::new();
        for entry in addresses.iter() {
            match Lookup::read(&self.reader, entry)
                .map_err(|error| Response::project_error(&error))?
            {
                Lookup::Invalid => listed(&mut invalid, entry),
                Lookup::Unknown => listed(&mut unknown, entry),
                Lookup::Found(found) => ids.extend(found.iter().map(|found| found.id)),
                Lookup::Ambiguous(ambiguity) => {
                    let _ = writeln!(ambiguous, "{ambiguity}");
                }
            }
        }
        if invalid.is_empty() && unknown.is_empty() && ambiguous.is_empty() {
            ids.sort_unstable();
            ids.dedup();
            return Ok(ids);
        }
        let mut text = ambiguous;
        if !invalid.is_empty() {
            let _ = writeln!(text, "not an email address: {invalid}");
        }
        if !unknown.is_empty() {
            let _ = writeln!(text, "no account of this project has the address {unknown}");
        }
        text.truncate(text.trim_end().len());
        Err(Response::usage(&text))
    }

    fn query(&self, table: TableId, query: &TableQuery) -> Response {
        let Some(page) = page::read(
            &self.reader,
            &self.plan.resolved,
            table,
            query,
            Some(&self.views),
        ) else {
            return Response::usage(&format_args!(
                "the {table} table is not served by the project runner"
            ));
        };
        match page {
            Ok(page) => Response::Page(Box::new(page)),
            Err(PageError::State(error)) => Response::project_error(&error),
            Err(error @ (PageError::Filter(_) | PageError::Sort { .. })) => Response::usage(&error),
        }
    }

    pub(super) fn reload_plan(&mut self) -> Response {
        let applied = LoadedPlan::load(&self.dir, self.scope)
            .and_then(|plan| self.apply_plan(plan, |_| Ok(())));
        Response::done(applied)
    }

    pub(super) fn plan_edit_refused(&mut self) -> Option<Response> {
        if self.status.is_stopping() {
            return Some(Response::refused(&STOPPING));
        }
        if self.status != RunnerState::PlanChanged && !self.plan_changed() {
            return None;
        }
        if self.status == RunnerState::Running {
            self.set_status(RunnerState::PlanChanged);
        }
        Some(Response::refused(&PLAN_CHANGED))
    }

    fn override_account(&mut self, account: &AccountRef, edits: &[OverrideEdit]) -> Response {
        if let Some(refused) = self.plan_edit_refused() {
            return refused;
        }
        let address = match address::override_source(&self.reader, account) {
            Ok(address) => address,
            Err(error) => return Response::from(ApiError::from(&error)),
        };
        let mut draft = self.plan.draft.clone();
        if let Err(error) = draft.edit_override(address, edits) {
            return Response::error(ApiErrorKind::Invalid, Msg::ErrorEngine, Some(&error));
        }
        if draft == self.plan.draft {
            return Response::Done {
                warnings: Box::default(),
            };
        }
        let applied = self
            .stage_plan(draft)
            .and_then(|(staged, plan)| self.apply_plan(plan, move |_| staged.install()));
        Response::done(applied)
    }

    pub(super) fn stage_plan(&self, draft: Plan) -> Result<(Staged, LoadedPlan), ProjectError> {
        let (staged, fingerprint) = draft.stage(&self.dir.plan())?;
        Ok((staged, LoadedPlan::new(&self.dir, draft, fingerprint)?))
    }

    pub(super) fn apply_plan(
        &mut self,
        plan: LoadedPlan,
        commit: impl FnOnce(&Transaction<'_>) -> Result<(), ProjectError> + Send + 'static,
    ) -> Result<Box<[Box<str>]>, ProjectError> {
        let before = Arc::clone(&self.plan.resolved);
        let after = Arc::clone(&plan.resolved);
        let identities = plan.identities.clone();
        let root = self.dir.root().to_path_buf();
        let at = OffsetDateTime::now_utc();
        let (retargeted, mut notes, selected) = self.state.write(move |tx| {
            identities.check(&Identities::bound(tx)?)?;
            let followed = follow_mode(tx, after.cutover.mode)?;
            let mut retargeted = retarget(tx, &after, Refusals::ChangedSince(&before))?;
            retargeted.changed.extend(followed);
            retargeted.changed.sort_unstable();
            retargeted.changed.dedup();
            let unmapped = unmapped_login_forms(tx, &before, &after)?;
            let selected = after.select_saved_csv(tx, &before, &root, at)?;
            commit(tx)?;
            Ok((retargeted, unmapped, selected))
        })?;
        let publish = if selected.moved() {
            Publish::Resync
        } else {
            Publish::PerAccount
        };
        notes.extend(selected.warning());
        self.adopt_plan(plan, retargeted, notes, publish)
    }

    fn adopt_plan(
        &mut self,
        plan: LoadedPlan,
        Retargeted { changed, refused }: Retargeted,
        notes: Vec<Box<str>>,
        publish: Publish,
    ) -> Result<Box<[Box<str>]>, ProjectError> {
        self.close_changed_asks(&plan.resolved);
        let kept = self
            .export_gate
            .kept(plan.resolved.export_concurrency())
            .map(|kept| {
                format!("export concurrency stays at {kept} until the runner restarts")
                    .into_boxed_str()
            });
        let mut warnings: Vec<Box<str>> = kept
            .into_iter()
            .chain(refused.into_iter().map(|loss| loss.detail))
            .chain(notes)
            .chain(plan.resolved.warnings().map(Box::from))
            .map(|text| self.warning(text))
            .collect();
        let reseeded = self.scheduler.set_plan(plan.resolved.clone());
        self.plan = plan;
        self.tests.clear();
        self.tokens.clear();
        self.snapshots.clear();
        self.resume_after_plan();
        reseeded?;
        if let Err(error) = self.publish_accounts(&changed, publish) {
            let text = self.warning(
                format!("the changed accounts are not shown until the next refresh: {error}")
                    .into_boxed_str(),
            );
            warnings.push(text);
        }
        Ok(warnings.into_boxed_slice())
    }

    pub(super) fn warning(&mut self, text: Box<str>) -> Box<str> {
        self.log(None, LogLevel::Warn, text.clone());
        text
    }

    pub(super) fn discard_plan_changes(&mut self) -> Response {
        match self.plan.draft.save(&self.dir.plan()) {
            Ok(fingerprint) => {
                self.plan.fingerprint = fingerprint;
                self.resume_after_plan();
                Response::Done {
                    warnings: Box::default(),
                }
            }
            Err(error) => Response::project_error(&error),
        }
    }

    pub(super) fn resume_after_plan(&mut self) {
        if self.status == RunnerState::PlanChanged {
            self.set_status(RunnerState::Running);
        }
    }
}

impl Response {
    pub(crate) fn error(kind: ApiErrorKind, msg: Msg, text: Option<&dyn Display>) -> Response {
        let args = text.map_or_else(Box::default, |text| {
            Box::new([Arg::display(&text)]) as Box<[Arg]>
        });
        Response::from(ApiError::new(kind, msg, args))
    }

    pub(crate) fn usage(text: &dyn Display) -> Response {
        Response::error(ApiErrorKind::Usage, Msg::ErrorEngine, Some(text))
    }

    pub(super) fn refused(text: &dyn Display) -> Response {
        Response::error(ApiErrorKind::Refused, Msg::ErrorEngine, Some(text))
    }

    fn done(applied: Result<Box<[Box<str>]>, ProjectError>) -> Response {
        match applied {
            Ok(warnings) => Response::Done { warnings },
            Err(error) => Response::project_error(&error),
        }
    }

    pub(crate) fn project_error(error: &ProjectError) -> Response {
        let kind = match error {
            ProjectError::Plan { .. }
            | ProjectError::PlanInvalid(_)
            | ProjectError::UnsupportedFormat { .. } => ApiErrorKind::Invalid,
            ProjectError::ScopeChanged { .. } | ProjectError::SideBound { .. } => {
                ApiErrorKind::Refused
            }
            ProjectError::Busy { .. } => ApiErrorKind::Busy,
            _ => ApiErrorKind::Archive,
        };
        Response::error(kind, Msg::ErrorEngine, Some(error))
    }
}

impl From<ApiError> for Response {
    fn from(error: ApiError) -> Response {
        Response::Error(Box::new(error))
    }
}
