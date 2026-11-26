/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::Connection;
use time::OffsetDateTime;
use vandelay_connect::Cx;
use vandelay_connect::detect::{self, Detection, ProbeLine, Query, Side};
use vandelay_connect::error::ConnectError;
use vandelay_connect::model::Groupware;
use vandelay_connect::plan::{SecretRef, SecretSlot};
use vandelay_engine::logging::{Level as LogLevel, Logger};
use vandelay_engine::net::budget::Budgets;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::net::token::Secret;
use vandelay_engine::net::token::registry::Tokens;
use vandelay_engine::sync::cancel::Cancel;

use crate::jobs::JobState;
use crate::plan::{Plan, PlanFingerprint, Scope};
use crate::project::lock::ProjectLock;
use crate::project::runner_file::RunnerInfo;
use crate::project::{ProjectDir, ProjectError};
use crate::report::files::{Files, Secrets};
use crate::runner::{InspectJob, RunnerState};
use crate::scheduler::{Discovery, discovered};
use crate::state::page::{self, PageError};
use crate::state::{Meta, StateStore};

use super::api::{
    AccountRef, ApiError, ApiErrorKind, OverrideEdit, ProjectEntry, Request, Response,
};
use super::detect::{Found, blocks as detection_blocks};
use super::error::FlowError;
use super::fields::FieldId;
use super::id::{StepId, TableId};
use super::msg::{Arg, Msg};
use super::ops::{OpsCtx, Tick, address, finished_at};
use super::serve::{Carried, Edited, Pending, Progress, Stage, ViewCtx};
use super::steps::StartDraft;
use super::table::TableQuery;
use super::value::FieldEdit;
use super::view::{Block, Issue, Level, Nav, StepView};

const STARTED: &str = "SELECT EXISTS (SELECT 1 FROM accounts \
     WHERE state NOT IN (?1, ?2) AND state NOT LIKE ?3)";
const SKIPPED: &str = "skipped%";
const NO_SECRET: &str = "detection needs no credentials";
const URL_MARK: &str = "://";

#[derive(Debug)]
pub struct Session {
    root: Option<PathBuf>,
    project: Option<ProjectDir>,
    state: Mutex<State>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsaved {
    pub basis: PlanFingerprint,
    pub pending: Vec<Pending>,
}

#[derive(Debug)]
struct State {
    draft: Box<Plan>,
    pending: Vec<Pending>,
    basis: Option<PlanFingerprint>,
}

impl State {
    fn rebase(&mut self, plan: PlanFingerprint) {
        if self.basis != Some(plan) {
            self.pending.clear();
            self.basis = Some(plan);
        }
    }
}

impl Session {
    pub fn new(root: Option<PathBuf>) -> Session {
        Session::with(root, None)
    }

    pub fn project(dir: PathBuf) -> Session {
        Session::with(None, Some(ProjectDir::new(dir)))
    }

    fn with(root: Option<PathBuf>, project: Option<ProjectDir>) -> Session {
        Session {
            root,
            project,
            state: Mutex::new(State {
                draft: Box::new(Plan::new(Scope::Server)),
                pending: Vec::new(),
                basis: None,
            }),
        }
    }

    pub fn request(&self, request: Request) -> Response {
        let result = match request {
            Request::Projects => self.projects().map(Response::Projects),
            Request::CreateProject { dir, scope } => self.create(dir, scope).map(Response::listing),
            Request::Open { dir } => self.open(dir).map(Response::listing),
            Request::Step { step } => self.step(step),
            Request::Edit { step, edits } => self.edit(step, edits),
            Request::Detect { input, side } => self.detect(&input, side, &mut |_| {}),
            Request::Account { id } => self.account(&id),
            Request::AccountLog { id, after } => self.account_log(&id, after),
            Request::Override { account, edits } => self.override_account(&account, &edits),
            Request::Inspect {
                account,
                target,
                page,
            } => self
                .finished_read(StepId::AccountDetail)
                .map(|(dir, read)| InspectJob::read_only(&read.conn, dir, &account, target, page)),
            Request::Report { format } => self.finished_files(|files| files.report(format)),
            Request::Download {
                kind,
                base_dn,
                temp_passwords,
                passphrase,
            } => self.finished_files(|files| {
                files.download(
                    kind,
                    base_dn.as_deref(),
                    temp_passwords,
                    passphrase.as_ref(),
                )
            }),
            _ => Err(ApiError::from(&FlowError::NeedsRunner)),
        };
        result.unwrap_or_else(|error| Response::Error(Box::new(error)))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn unsaved(&self) -> Option<Unsaved> {
        let state = self.state();
        match state.basis {
            Some(basis) if !state.pending.is_empty() => Some(Unsaved {
                basis,
                pending: state.pending.clone(),
            }),
            _ => None,
        }
    }

    fn projects(&self) -> Result<Vec<ProjectEntry>, ApiError> {
        let Some(root) = &self.root else {
            return Ok(Vec::new());
        };
        let children = match fs::read_dir(root) {
            Ok(children) => children,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(ApiError::from(&ProjectError::Io {
                    path: root.clone(),
                    source,
                }));
            }
        };
        let mut entries: Vec<ProjectEntry> = children
            .flatten()
            .filter_map(|child| ProjectEntry::listed(&ProjectDir::new(child.path())))
            .collect();
        entries.sort_unstable_by(|a, b| a.dir.cmp(&b.dir));
        Ok(entries)
    }

    fn within_root(&self, dir: &Path) -> Result<(), ApiError> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        let mut components = dir.strip_prefix(root).ok().map(Path::components);
        let child = components.as_mut().and_then(Iterator::next);
        let rest = components.as_mut().and_then(Iterator::next);
        match (child, rest) {
            (Some(Component::Normal(_)), None) => Ok(()),
            _ => Err(ApiError::new(
                ApiErrorKind::Refused,
                Msg::ErrorOutsideRoot,
                Box::new([Arg::path(dir), Arg::path(root)]),
            )),
        }
    }

    pub fn create(&self, dir: PathBuf, scope: Scope) -> Result<(Session, ProjectEntry), ApiError> {
        self.unbound()?;
        self.within_root(&dir)?;
        let project = ProjectDir::new(dir);
        project
            .create_project(scope)
            .map_err(|error| ApiError::from(&error))?;
        Session::bind(project)
    }

    pub fn open(&self, dir: PathBuf) -> Result<(Session, ProjectEntry), ApiError> {
        self.unbound()?;
        self.within_root(&dir)?;
        Session::bind(ProjectDir::new(dir))
    }

    fn bind(project: ProjectDir) -> Result<(Session, ProjectEntry), ApiError> {
        let entry = ProjectEntry::open(&project)?;
        Ok((Session::with(None, Some(project)), entry))
    }

    fn unbound(&self) -> Result<(), ApiError> {
        match self.project {
            Some(_) => Err(ApiError::from(&FlowError::Bound)),
            None => Ok(()),
        }
    }

    fn step(&self, step: StepId) -> Result<Response, ApiError> {
        if step == StepId::AccountDetail {
            return Err(ApiError::new(
                ApiErrorKind::Usage,
                Msg::ErrorAccountDetailNeedsAccount,
                Box::default(),
            ));
        }
        let view = match &self.project {
            Some(project) => {
                let read = ReadOnly::open(project)?;
                read.plan.reachable(step)?;
                if let Some(view) = read
                    .ops(project)
                    .step(step)
                    .map_err(|error| ApiError::from(&error))?
                {
                    return Ok(Response::Step(Box::new(view)));
                }
                let detected = Found::load(&read.conn).map_err(|error| ApiError::from(&error))?;
                let mut state = self.state();
                state.rebase(read.fingerprint);
                let mut view = StepView::form(
                    &read.plan,
                    step,
                    ViewCtx::new(Stage::Project, &state.pending, &detected),
                );
                if let Some(view) = &mut view {
                    let now = OffsetDateTime::now_utc();
                    view.add_discovery(&read.conn, &read.plan, now)
                        .map_err(|error| ApiError::from(&error))?;
                    if finished_at(&read.conn, now)
                        .map_err(|error| ApiError::from(&error))?
                        .is_some()
                    {
                        view.blocks.insert(
                            0,
                            Block::notice(Level::Info, Msg::NoticeProjectFinished, Box::default()),
                        );
                    }
                }
                view
            }
            None if step == StepId::Start => {
                let state = self.state();
                StepView::form(
                    &state.draft,
                    step,
                    ViewCtx::new(Stage::Draft, &state.pending, &[]),
                )
            }
            None => return Err(ApiError::unreachable(step)),
        };
        view.map(|view| Response::Step(Box::new(view)))
            .ok_or_else(|| ApiError::from(&FlowError::NeedsRunner))
    }

    pub fn finished(&self) -> Result<bool, ApiError> {
        let Some(project) = &self.project else {
            return Ok(false);
        };
        project.finished().map_err(|error| ApiError::from(&error))
    }

    fn finished_files(
        &self,
        serve: impl FnOnce(&Files<'_>) -> Response,
    ) -> Result<Response, ApiError> {
        let (project, read) = self.finished_read(StepId::Verify)?;
        Ok(serve(&Files {
            reader: &read.conn,
            dir: project,
            plan: &read.plan,
            secrets: Secrets::Finished,
        }))
    }

    fn finished_read(&self, step: StepId) -> Result<(&ProjectDir, ReadOnly), ApiError> {
        let project = self.bound(step)?;
        let read = ReadOnly::open(project)?;
        if finished_at(&read.conn, OffsetDateTime::now_utc())
            .map_err(|error| ApiError::from(&error))?
            .is_none()
        {
            return Err(ApiError::from(&FlowError::NeedsRunner));
        }
        Ok((project, read))
    }

    fn account(&self, account: &AccountRef) -> Result<Response, ApiError> {
        let project = self.bound(StepId::AccountDetail)?;
        let read = ReadOnly::open(project)?;
        read.ops(project)
            .account(account)
            .map(|view| Response::Step(Box::new(view)))
            .map_err(|error| ApiError::from(&error))
    }

    fn account_log(&self, account: &AccountRef, after: u64) -> Result<Response, ApiError> {
        let project = self.bound(StepId::AccountDetail)?;
        let read = ReadOnly::open(project)?;
        read.ops(project)
            .log(account, after)
            .map(|(lines, next)| Response::Log { lines, next })
            .map_err(|error| ApiError::from(&error))
    }

    pub fn query(&self, table: TableId, query: &TableQuery) -> Response {
        self.read_table(table, query)
            .unwrap_or_else(|error| Response::Error(Box::new(error)))
    }

    fn read_table(&self, table: TableId, query: &TableQuery) -> Result<Response, ApiError> {
        let project = self
            .project
            .as_ref()
            .ok_or_else(|| ApiError::from(&FlowError::NeedsRunner))?;
        let read = ReadOnly::open(project)?;
        match page::read(&read.conn, &read.plan, table, query, None) {
            Some(Ok(page)) => Ok(Response::Page(Box::new(page))),
            Some(Err(PageError::State(error))) => Err(ApiError::from(&error)),
            Some(Err(error)) => Err(ApiError::new(
                ApiErrorKind::Usage,
                Msg::ErrorEngine,
                Box::new([Arg::display(&error)]),
            )),
            None => Err(ApiError::from(&FlowError::NeedsRunner)),
        }
    }

    fn bound(&self, step: StepId) -> Result<&ProjectDir, ApiError> {
        self.project
            .as_ref()
            .ok_or_else(|| ApiError::unreachable(step))
    }

    fn writable(&self) -> Result<(), ApiError> {
        if self.finished()? {
            return Err(ApiError::from(&ProjectError::Finished));
        }
        Ok(())
    }

    fn edit(&self, step: StepId, mut edits: Vec<FieldEdit>) -> Result<Response, ApiError> {
        self.writable()?;
        let mut state = self.state();
        let edited = match &self.project {
            Some(project) => {
                let saved = project
                    .edit_draft(|draft| {
                        let loaded = PlanFingerprint::of_file(&project.plan())?;
                        let detected = Found::load(draft.state)?;
                        let pending = match state.basis == Some(loaded) {
                            true => state.pending.as_slice(),
                            false => &[],
                        };
                        let ctx = ViewCtx::new(Stage::Project, pending, &detected);
                        let discovery =
                            Discovery::read_for(draft.state, step, OffsetDateTime::now_utc())?;
                        let untick = draft.plan.untick(
                            draft.state,
                            discovery.as_ref(),
                            Tick::Plain,
                            &mut edits,
                        )?;
                        let original = untick.is_some().then(|| draft.plan.clone());
                        let mut edited = draft
                            .plan
                            .reachable(step)
                            .and_then(|()| draft.plan.keep_source_system(draft.state, &edits))
                            .and_then(|()| draft.plan.edit(step, edits, ctx));
                        let accepted = matches!(edited, Ok(Edited { pending: None, .. }));
                        if let (Some(untick), Some(original), true) = (
                            untick.and_then(|untick| untick.clears(draft.plan)),
                            original,
                            accepted,
                        ) {
                            *draft.plan = original;
                            edited = Err(ApiError::new(
                                ApiErrorKind::Refused,
                                Msg::ErrorUntickNeedsRunner,
                                Box::new([Arg::Count(u64::from(untick.movable))]),
                            ));
                        }
                        if let Ok(Edited { view, .. }) = &mut edited {
                            view.add_discovery(draft.state, draft.plan, OffsetDateTime::now_utc())?;
                        }
                        match &edited {
                            Ok(Edited {
                                pending: None,
                                touched,
                                detected: filled,
                                ..
                            }) => {
                                Found::forget(draft.state, touched.iter().chain(filled).copied())?
                            }
                            Ok(Edited { unconfirmed, .. }) if !unconfirmed.is_empty() => {
                                Found::forget(draft.state, unconfirmed.iter().copied())?;
                            }
                            _ => {}
                        }
                        Ok((loaded, edited))
                    })
                    .map_err(|error| ApiError::from(&error))?;
                let (loaded, edited) = saved.value;
                state.rebase(loaded);
                state.basis = Some(saved.fingerprint);
                let mut edited = edited?;
                edited
                    .view
                    .issues
                    .extend(saved.warnings.into_iter().map(Issue::apply_warning));
                edited
            }
            None if step == StepId::Start => {
                let mut draft = match draft_scope(&edits) {
                    Some(scope) => Box::new(Plan::new(scope)),
                    None => state.draft.clone(),
                };
                let edited = draft.edit(step, edits, ViewCtx::new(Stage::Draft, &[], &[]))?;
                if edited.pending.is_none() {
                    state.draft = draft;
                }
                edited
            }
            None => return Err(ApiError::unreachable(step)),
        };
        let Edited {
            view,
            pending,
            carried,
            ..
        } = edited;
        state.pending.retain(|kept| kept.step != step);
        state.pending.extend(pending);
        if let Some(Carried { step, pending }) = carried {
            state.pending.retain(|kept| kept.step != step);
            state.pending.extend(pending);
        }
        Ok(Response::Step(Box::new(view)))
    }

    fn override_account(
        &self,
        account: &AccountRef,
        edits: &[OverrideEdit],
    ) -> Result<Response, ApiError> {
        let project = self
            .project
            .as_ref()
            .ok_or_else(|| ApiError::from(&FlowError::NeedsRunner))?;
        self.writable()?;
        let saved = project
            .edit_draft(|draft| {
                Ok(address::override_source(draft.state, account)
                    .map_err(|error| ApiError::from(&error))
                    .and_then(|address| {
                        draft.plan.edit_override(address, edits).map_err(|error| {
                            ApiError::new(
                                ApiErrorKind::Invalid,
                                Msg::ErrorEngine,
                                Box::new([Arg::display(&error)]),
                            )
                        })
                    }))
            })
            .map_err(|error| ApiError::from(&error))?;
        saved.value?;
        Ok(Response::Done {
            warnings: saved.warnings,
        })
    }

    pub fn detect(
        &self,
        input: &str,
        side: Side,
        on_line: &mut dyn FnMut(&ProbeLine),
    ) -> Result<Response, ApiError> {
        self.writable()?;
        let step = StepId::detecting(side);
        let Ok(query) = input.parse::<Query>() else {
            let mut view = self.detect_view(step)?;
            let trimmed = input.trim();
            let msg = if trimmed.is_empty() {
                Msg::IssueDetectEmpty
            } else if trimmed.contains(URL_MARK) {
                Msg::IssueDetectUrl
            } else {
                Msg::IssueDetectInput
            };
            view.issues.push(Issue {
                field: None,
                level: Level::Error,
                msg,
                args: Box::new([Arg::Text(trimmed.into())]),
            });
            return Ok(Response::Step(Box::new(view)));
        };
        if let Some(project) = &self.project
            && ProjectLock::is_held(project).map_err(|error| ApiError::from(&error))?
        {
            RunnerInfo::check_protocol(project).map_err(|error| ApiError::from(&error))?;
            return Err(ApiError::from(&ProjectError::Busy {
                path: project.lock(),
            }));
        }
        let detection = probe(&query, side, on_line);
        self.detected(&detection, side)
    }

    fn detected(&self, detection: &Detection, side: Side) -> Result<Response, ApiError> {
        if let Some(project) = &self.project {
            let found = Found::of(detection);
            let at = OffsetDateTime::now_utc();
            project
                .edit_draft(|draft| Found::replace(draft.state, side, &found, at))
                .map_err(|error| ApiError::from(&error))?;
        }
        let mut view = self.detect_view(StepId::detecting(side))?;
        let at = view
            .blocks
            .iter()
            .position(|block| {
                matches!(
                    block,
                    Block::Fields {
                        section: Msg::SectionSourceSystem,
                        ..
                    }
                )
            })
            .map_or_else(
                || {
                    view.blocks
                        .iter()
                        .position(|block| matches!(block, Block::Guide { .. }))
                        .unwrap_or(view.blocks.len())
                },
                |mirror| mirror + 1,
            );
        let rest = view.blocks.split_off(at);
        detection_blocks(detection, side, &mut view.blocks);
        view.blocks.extend(rest);
        Ok(Response::Step(Box::new(view)))
    }

    fn detect_view(&self, step: StepId) -> Result<StepView, ApiError> {
        let Some(project) = &self.project else {
            return Ok(StepView {
                step,
                title: step.title(),
                blocks: Vec::new(),
                issues: Vec::new(),
                nav: Nav::default(),
                cli: Box::default(),
            });
        };
        let read = ReadOnly::open(project)?;
        let detected = Found::load(&read.conn).map_err(|error| ApiError::from(&error))?;
        let mut state = self.state();
        state.rebase(read.fingerprint);
        let ctx = ViewCtx::new(Stage::Project, &state.pending, &detected);
        let mut view = StepView::form(&read.plan, step, ctx)
            .ok_or_else(|| ApiError::from(&FlowError::NeedsRunner))?;
        view.fix_source_system(&read.conn)
            .map_err(|error| ApiError::from(&error))?;
        Ok(view)
    }
}

fn probe(query: &Query, side: Side, on_line: &mut dyn FnMut(&ProbeLine)) -> Detection {
    let budgets = Budgets::default();
    let cancel = Cancel::default();
    let logger = Logger::new(LogLevel::Quiet);
    let tokens = Tokens::new(cancel.clone(), logger.clone());
    let cx = Cx {
        budgets: &budgets,
        tokens: &tokens,
        cancel: &cancel,
        logger: &logger,
        secrets: &no_secret,
        refused: &Cx::ignore_refusal,
        host: None,
        tls: TlsPolicy::Verify,
        groupware: Groupware::Read,
    };
    detect::run(query, side, &cx, on_line)
}

fn no_secret(_: SecretSlot<'_>, _: &SecretRef) -> Result<Secret, ConnectError> {
    Err(ConnectError::Secret(NO_SECRET.into()))
}

impl Response {
    fn listing((_, entry): (Session, ProjectEntry)) -> Response {
        Response::Projects(vec![entry])
    }
}

impl Plan {
    pub fn reachable(&self, step: StepId) -> Result<(), ApiError> {
        let form = FieldId::of_step(step).next().is_some();
        if form && !step.in_scope(self.scope) {
            return Err(ApiError::from(&FlowError::NotInScope(step)));
        }
        Ok(())
    }
}

fn draft_scope(edits: &[FieldEdit]) -> Option<Scope> {
    let edit = edits.iter().find(|edit| edit.field == FieldId::Scope)?;
    let value = FieldId::Scope.spec().kind.accept(edit.value.clone()).ok()?;
    StartDraft::parse_scope(&value).ok()
}

struct ReadOnly {
    conn: Connection,
    plan: Plan,
    fingerprint: PlanFingerprint,
}

impl ReadOnly {
    fn open(project: &ProjectDir) -> Result<ReadOnly, ApiError> {
        let failed = |error| match error {
            ProjectError::StateUninitialised => ApiError::no_project(project.root()),
            error => ApiError::from(&error),
        };
        let (conn, meta) = StateStore::open_read_only(&project.state()).map_err(failed)?;
        let (plan, fingerprint) = Plan::load(&project.plan(), meta.scope).map_err(failed)?;
        Ok(ReadOnly {
            conn,
            plan,
            fingerprint,
        })
    }

    fn ops<'a>(&'a self, dir: &'a ProjectDir) -> OpsCtx<'a> {
        OpsCtx {
            dir,
            plan: &self.plan,
            fingerprint: self.fingerprint,
            conn: &self.conn,
            now: OffsetDateTime::now_utc(),
            live: None,
            preflight_live: false,
        }
    }
}

impl ProjectEntry {
    fn open(project: &ProjectDir) -> Result<ProjectEntry, ApiError> {
        let (conn, meta) =
            StateStore::open_read_only(&project.state()).map_err(|error| match error {
                ProjectError::StateUninitialised => ApiError::no_project(project.root()),
                error => ApiError::from(&error),
            })?;
        ProjectEntry::read(project, &conn, &meta).map_err(|error| ApiError::from(&error))
    }

    fn listed(project: &ProjectDir) -> Option<ProjectEntry> {
        let (conn, meta) = StateStore::open_read_only(&project.state()).ok()?;
        Some(
            ProjectEntry::read(project, &conn, &meta).unwrap_or_else(|error| ProjectEntry {
                dir: project.root().to_path_buf(),
                id: meta.project_id.as_str().into(),
                scope: meta.scope,
                step: StepId::Start,
                runner: None,
                finished: None,
                error: Some(Box::new(ApiError::from(&error))),
            }),
        )
    }

    fn read(
        project: &ProjectDir,
        conn: &Connection,
        meta: &Meta,
    ) -> Result<ProjectEntry, ProjectError> {
        let started: bool = conn.query_row(
            STARTED,
            (
                JobState::Discovered.name(),
                JobState::Selected.name(),
                SKIPPED,
            ),
            |row| row.get(0),
        )?;
        let finished = if started {
            finished_at(conn, OffsetDateTime::now_utc())?
        } else {
            None
        };
        let progress = if finished.is_some() {
            Progress::Finished
        } else if started {
            Progress::Started
        } else if discovered(conn)? {
            Progress::Discovered
        } else {
            Progress::Fresh
        };
        let (plan, _) = Plan::load(&project.plan(), meta.scope)?;
        let alive = RunnerInfo::live_pid(project)?.is_some();
        Ok(ProjectEntry {
            dir: project.root().to_path_buf(),
            id: meta.project_id.as_str().into(),
            scope: meta.scope,
            step: StepId::resume(&plan, progress),
            runner: alive.then_some(RunnerState::Running),
            finished: finished.and_then(|at| OffsetDateTime::from_unix_timestamp(at).ok()),
            error: None,
        })
    }
}

impl ApiError {
    fn no_project(dir: &Path) -> ApiError {
        ApiError::new(
            ApiErrorKind::NotFound,
            Msg::ErrorNoProject,
            Box::new([Arg::path(dir)]),
        )
    }

    fn unreachable(step: StepId) -> ApiError {
        ApiError::from(&FlowError::Unreachable {
            step,
            missing: StepId::Start,
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/session/tests.rs"]
mod tests;
