/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[cfg(vandelay_tests)]
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, select};
use rusqlite::Connection;
use time::OffsetDateTime;
#[cfg(vandelay_tests)]
use url::Url;
use vandelay_connect::Snapshots;
use vandelay_engine::error::Error;
#[cfg(vandelay_tests)]
use vandelay_engine::failpoint::Failpoints;
use vandelay_engine::logging::{EVENT_CAPACITY, Event, EventTx, LogLevel, Logger, RunTag, Sink};
use vandelay_engine::net::budget::Budgets;
use vandelay_engine::net::token::registry::Tokens;
use vandelay_engine::sync::cancel::Cancel;

use crate::flow::api::{ApiError, ApiErrorKind, Request, Response};
use crate::flow::event::{ApiEvent, OutcomeView, RetryView};
use crate::flow::msg::{Arg, Msg};
use crate::flow::ops::finished_at;
use crate::jobs::{AccountId, Owner, RefusedRow, TaskKind, TaskOutcome, execute};
use crate::plan::{Plan, PlanFingerprint, Scope};
use crate::preflight::{self, SampleSize};
use crate::project::binding::{Identities, follow_mode};
use crate::project::{ProjectDir, ProjectError};
use crate::scheduler::{
    Admission, Finished, Refusals, Retargeted, Running, Scheduler, Task, retarget,
};
use crate::secrets::VaultHandle;
use crate::state::StateHandle;
use crate::state::audit::{AuditMark, PipelineStop};
use crate::state::trash::{self, Sweep};

use super::RunEnd;
use super::attempt::{Attempts, Job, RUNNER_TAG};
use super::command::Command;
use super::ctx::{ExportGate, JobCtx};
use super::hub::{Hub, Totals};
use super::logs::LogFiles;
use super::mode::{Activity, QuietStop, RunnerMode};
use super::secrets::{EnvSecrets, SecretCache};
use super::state::RunnerState;
use super::view::Views;

mod asks;
mod download;
mod events;
mod form;
mod inspect;
mod leftover;
mod log;
mod request;
mod select;
mod test;

use self::asks::{Asks, Waiter};
use self::form::Forms;
use self::test::Tests;

use self::request::Publish;

pub(crate) use self::inspect::InspectJob;

const TICK: Duration = Duration::from_secs(1);
const JOB_THREAD: &str = "job";
const NOT_RUNNING: &str = "the project runner is stopping or waiting for a plan reload";
const STOPPING: &str = "the project runner is stopping";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    Busy,
    Scheduled,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stopping {
    No,
    Finished,
    Requested,
}

pub struct LoadedPlan {
    pub draft: Plan,
    pub resolved: Arc<Plan>,
    pub fingerprint: PlanFingerprint,
    pub identities: Identities,
}

impl LoadedPlan {
    pub fn load(dir: &ProjectDir, scope: Scope) -> Result<LoadedPlan, ProjectError> {
        let (draft, fingerprint) = Plan::load(&dir.plan(), scope)?;
        LoadedPlan::new(dir, draft, fingerprint)
    }

    pub fn new(
        dir: &ProjectDir,
        draft: Plan,
        fingerprint: PlanFingerprint,
    ) -> Result<LoadedPlan, ProjectError> {
        draft.validate().map_err(ProjectError::PlanInvalid)?;
        let identities = Identities::of(&draft);
        let mut resolved = draft.clone();
        if let Some(source) = resolved.source.as_mut() {
            source.resolve_paths(dir.root());
        }
        resolved.selection.resolve_paths(dir.root());
        Ok(LoadedPlan {
            draft,
            resolved: Arc::new(resolved),
            fingerprint,
            identities,
        })
    }

    pub(super) fn admission(&self, dir: &ProjectDir) -> Admission {
        Admission {
            fingerprint: self.fingerprint,
            identities: self.identities.clone(),
            plan_file: dir.plan(),
        }
    }
}

pub struct Setup {
    pub mode: RunnerMode,
    pub dir: ProjectDir,
    pub state: StateHandle,
    pub reader: Connection,
    pub scope: Scope,
    pub plan: LoadedPlan,
    pub vault: VaultHandle,
    pub env: EnvSecrets,
    #[cfg(vandelay_tests)]
    pub failpoints: Failpoints,
    pub first_seq: u64,
    pub audit_mark: AuditMark,
    pub commands: Receiver<Command>,
    pub notify: Sender<Command>,
}

pub struct Dispatcher {
    mode: RunnerMode,
    status: RunnerState,
    dir: ProjectDir,
    state: StateHandle,
    reader: Connection,
    scheduler: Scheduler,
    scope: Scope,
    plan: LoadedPlan,
    vault: VaultHandle,
    env: EnvSecrets,
    asks: Asks,
    forms: Forms,
    tests: Tests,
    #[cfg(vandelay_tests)]
    failpoints: Failpoints,
    #[cfg(vandelay_tests)]
    source_origin: Option<Url>,
    #[cfg(vandelay_tests)]
    allow_route: Option<(IpAddr, IpAddr)>,
    hub: Hub,
    logs: LogFiles,
    audit_mark: AuditMark,
    attempts: Attempts,
    running: Running,
    totals: Totals,
    published: Totals,
    views: Views,
    cancel: Cancel,
    budgets: Budgets,
    tokens: Tokens,
    export_gate: Arc<ExportGate>,
    snapshots: Snapshots,
    inspecting: Arc<AtomicUsize>,
    events: Receiver<Event>,
    sink: Sender<Event>,
    commands: Receiver<Command>,
    notify: Sender<Command>,
    prompts: u64,
    served: bool,
    stopping: Stopping,
    opened_finished: bool,
    refused_row: RefusedRow,
    dirty: bool,
    last_pass: Instant,
    quiet_since: Option<Instant>,
}

impl Dispatcher {
    pub fn new(setup: Setup) -> Dispatcher {
        let (sink, events) = bounded(EVENT_CAPACITY);
        let logs = LogFiles::new(setup.dir.logs());
        let cancel = Cancel::default();
        let runner_log = Logger::new(setup.plan.resolved.advanced.log_level.engine())
            .with_sink(Sink::Channel(EventTx::new(sink.clone(), RUNNER_TAG)));
        let tokens = Tokens::new(cancel.clone(), runner_log);
        Dispatcher {
            mode: setup.mode,
            status: RunnerState::Locked,
            scheduler: Scheduler::new(setup.state.clone(), setup.plan.resolved.clone()),
            dir: setup.dir,
            state: setup.state,
            reader: setup.reader,
            scope: setup.scope,
            plan: setup.plan,
            vault: setup.vault,
            env: setup.env,
            asks: Asks::default(),
            forms: Forms::default(),
            tests: Tests::default(),
            #[cfg(vandelay_tests)]
            failpoints: setup.failpoints,
            #[cfg(vandelay_tests)]
            source_origin: None,
            #[cfg(vandelay_tests)]
            allow_route: None,
            hub: Hub::new(setup.first_seq),
            logs,
            audit_mark: setup.audit_mark,
            attempts: Attempts::default(),
            running: Running::default(),
            totals: Totals::default(),
            published: Totals::default(),
            views: Views::default(),
            cancel,
            budgets: Budgets::default(),
            tokens,
            export_gate: Arc::default(),
            snapshots: Snapshots::default(),
            inspecting: Arc::default(),
            events,
            sink,
            commands: setup.commands,
            notify: setup.notify,
            prompts: setup.first_seq,
            served: false,
            stopping: Stopping::No,
            opened_finished: false,
            refused_row: RefusedRow::default(),
            dirty: true,
            last_pass: Instant::now(),
            quiet_since: None,
        }
    }

    pub fn run(mut self) -> Result<RunEnd, ProjectError> {
        let result = self.serve();
        if result.is_err() {
            self.set_status(RunnerState::Draining);
            self.attempts.jobs().for_each(|(_, cancel)| cancel.drain());
        }
        self.settle_jobs();
        self.drain_events();
        let ending = result.and_then(|()| self.ending());
        self.set_status(RunnerState::Stopped);
        Ok(RunEnd {
            ending: ending?,
            stops: PipelineStop::since(&self.reader, self.audit_mark)?,
            leftovers: self.leftovers()?,
        })
    }

    fn settle_jobs(&mut self) {
        while !self.attempts.is_empty() {
            select! {
                recv(self.events) -> event => {
                    if let Ok(event) = event {
                        let _ = self.on_event(event);
                    }
                }
                recv(self.commands) -> command => match command {
                    Ok(command) => {
                        let _ = self.on_command(command);
                    }
                    Err(_) => break,
                },
            }
        }
    }

    fn serve(&mut self) -> Result<(), ProjectError> {
        self.opened_finished = finished_at(&self.reader, OffsetDateTime::now_utc())?.is_some();
        if !self.opened_finished {
            for kept in trash::sweep(&self.state, self.dir.root(), Sweep::All)?.kept {
                self.log(None, LogLevel::Warn, kept.to_string().into_boxed_str());
            }
            let plan = Arc::clone(&self.plan.resolved);
            let retargeted = self.state.write(move |tx| {
                follow_mode(tx, plan.cutover.mode)?;
                retarget(tx, &plan, Refusals::All)
            })?;
            for loss in retargeted.refused {
                self.warning(loss.detail);
            }
            self.scheduler.requeue_stale()?;
        }
        self.set_status(RunnerState::Running);
        loop {
            if self.last_pass.elapsed() >= TICK {
                self.dirty = true;
            }
            if self.dirty {
                self.dirty = false;
                self.last_pass = Instant::now();
                self.dispatch()?;
                let now = Instant::now();
                self.fail_unwatched_asks(now);
                self.expire_device_codes(now);
                self.flush_totals();
                if self.should_exit()? {
                    return Ok(());
                }
            }
            select! {
                recv(self.events) -> event => {
                    if let Ok(event) = event {
                        self.on_event(event)?;
                    }
                }
                recv(self.commands) -> command => {
                    if let Ok(command) = command {
                        self.dirty = true;
                        self.on_command(command)?;
                    }
                }
                default(TICK) => self.dirty = true,
            }
        }
    }

    fn finished(&self) -> Result<bool, ProjectError> {
        Ok(self.opened_finished || finished_at(&self.reader, OffsetDateTime::now_utc())?.is_some())
    }

    fn dispatch(&mut self) -> Result<(), ProjectError> {
        self.dequeue()?;
        if self.attempts.is_empty() {
            self.snapshots.clear();
        }
        Ok(())
    }

    fn dequeue(&mut self) -> Result<(), ProjectError> {
        if self.holds_may_stop() {
            self.stop_held()?;
        }
        if self.status == RunnerState::Running && self.plan_changed() {
            self.set_status(RunnerState::PlanChanged);
        }
        if self.opened_finished
            || !self.status.dequeues()
            || (self.mode.waits_for_request() && !self.served)
        {
            return Ok(());
        }
        let parallel = usize::from(self.plan.resolved.cutover.parallel_accounts.get());
        let now = OffsetDateTime::now_utc();
        let slots = self.refused_row.slots(parallel);
        while self.running.len() < slots {
            let Some(task) = self.scheduler.next(now, &self.running)? else {
                break;
            };
            self.start_task(task)?;
        }
        Ok(())
    }

    fn plan_changed(&self) -> bool {
        !self.plan.fingerprint.matches_file(&self.dir.plan())
    }

    fn should_exit(&mut self) -> Result<bool, ProjectError> {
        if self.status == RunnerState::Draining {
            return Ok(self.attempts.is_empty());
        }
        let activity = self.activity()?;
        let idle_for = if activity.is_unwatched() {
            self.quiet_since.get_or_insert_with(Instant::now).elapsed()
        } else {
            self.quiet_since = None;
            Duration::ZERO
        };
        Ok(self.mode.exits(activity, idle_for))
    }

    fn activity(&mut self) -> Result<Activity, ProjectError> {
        let work = self.work()?;
        Ok(Activity {
            served: self.served,
            busy: work == Work::Busy,
            scheduled: work == Work::Scheduled,
            watchers: self.hub.subscribers(),
        })
    }

    fn work(&mut self) -> Result<Work, ProjectError> {
        if !self.attempts.is_empty() || self.inspecting.load(Ordering::Acquire) > 0 {
            Ok(Work::Busy)
        } else if self.opened_finished {
            Ok(Work::None)
        } else if self.scheduler.next_due()?.is_some() {
            Ok(Work::Busy)
        } else if self.scheduler.has_scheduled_work()? {
            Ok(Work::Scheduled)
        } else {
            Ok(Work::None)
        }
    }

    fn ctx(&self, tag: RunTag, cancel: Cancel, account: Option<AccountId>) -> JobCtx {
        JobCtx {
            state: self.state.clone(),
            cancel,
            budgets: self.budgets.clone(),
            tokens: self.tokens.clone(),
            events: EventTx::new(self.sink.clone(), tag),
            plan: self.plan.resolved.clone(),
            fingerprint: self.plan.fingerprint,
            identities: self.plan.identities.clone(),
            project: self.dir.clone(),
            account,
            owner: Owner::ReuseOnly,
            notify: self.notify.clone(),
            export_gate: self.export_gate.clone(),
            snapshots: self.snapshots.pinned(),
            secrets: SecretCache::new(
                self.vault.clone(),
                self.env.clone(),
                self.notify.clone(),
                self.plan.resolved.clone(),
                tag.run,
            ),
            #[cfg(vandelay_tests)]
            failpoints: self.failpoints.clone(),
            #[cfg(vandelay_tests)]
            source_origin: self.source_origin.clone(),
            #[cfg(vandelay_tests)]
            allow_route: self.allow_route,
            meter: self.attempts.meter(tag.run).cloned(),
        }
    }

    fn start_task(&mut self, task: Task) -> Result<(), ProjectError> {
        let attempt = self.scheduler.attempt(task.id)?;
        let cancel = self.cancel.child();
        let tag = self.attempts.begin(Job::Task(task), cancel.clone())?;
        self.running.start(task.account, task.kind);
        let mut ctx = self.ctx(tag, cancel, task.account);
        ctx.owner = attempt.map_or(Owner::ReuseOnly, Owner::Attempt);
        let run = tag.run;
        self.spawn_job(
            run,
            move || {
                ctx.sweep_trash();
                let outcome = execute(&task, &mut ctx);
                ctx.settle_secrets(outcome.run.error.as_ref());
                Command::TaskDone {
                    run,
                    outcome: Box::new(outcome),
                }
            },
            Command::task_panicked,
        );
        self.count_running();
        match task.account {
            Some(id) => self.publish_account(id),
            None => Ok(()),
        }
    }

    fn start_preflight(&mut self, sample: SampleSize) -> Response {
        if !self.status.dequeues() {
            return Response::refused(&NOT_RUNNING);
        }
        if self.attempts.has_preflight() {
            return Response::error(ApiErrorKind::Busy, Msg::ErrorBusy, None);
        }
        match self.scheduler.select() {
            Ok(warnings) => warnings.into_iter().for_each(|text| {
                self.warning(text.into());
            }),
            Err(error) => return Response::from(error),
        }
        if let Err(error) = self.publish_accounts(&[], Publish::Resync) {
            return Response::project_error(&error);
        }
        let cancel = self.cancel.child();
        let tag = match self.attempts.begin(Job::Preflight, cancel.clone()) {
            Ok(tag) => tag,
            Err(error) => return Response::project_error(&error),
        };
        let ctx = self.ctx(tag, cancel, None);
        let run = tag.run;
        self.spawn_job(
            run,
            move || {
                let result = preflight::run(&ctx, sample);
                ctx.settle_secrets(result.as_ref().err());
                Command::PreflightDone {
                    run,
                    error: result.err().map(|error| Box::new(ApiError::from(&error))),
                }
            },
            Command::preflight_panicked,
        );
        self.count_running();
        Response::Accepted {
            tasks: Vec::new(),
            accounts: Box::default(),
        }
    }

    fn spawn_job(
        &self,
        run: u32,
        body: impl FnOnce() -> Command + Send + 'static,
        panicked: fn(u32) -> Command,
    ) {
        let notify = self.notify.clone();
        let spawned = thread::Builder::new()
            .name(JOB_THREAD.into())
            .spawn(move || {
                let command =
                    catch_unwind(AssertUnwindSafe(body)).unwrap_or_else(|_| panicked(run));
                let _ = notify.send(command);
            });
        if spawned.is_err() {
            let _ = self.notify.send(panicked(run));
        }
    }

    fn on_command(&mut self, command: Command) -> Result<(), ProjectError> {
        match command {
            Command::Request {
                actor,
                request,
                reply,
            } => {
                self.served = true;
                match *request {
                    Request::Inspect {
                        account,
                        target,
                        page,
                    } => self.inspect(&account, target, page, reply),
                    Request::Test { what } => self.test(actor, what, reply),
                    request => {
                        let _ = reply.send(self.handle(actor, request));
                    }
                }
                Ok(())
            }
            Command::Subscribe {
                filter,
                after,
                reply,
            } => {
                let _ = reply.send(self.hub.subscribe(filter, after));
                Ok(())
            }
            Command::Unsaved { actor, unsaved } => {
                self.adopt_unsaved(&actor, unsaved);
                Ok(())
            }
            Command::Stop => self.stop(),
            Command::StopIfQuiet { reply } => {
                let mut activity = self.activity()?;
                if activity.busy {
                    activity.scheduled = self.scheduler.has_scheduled_work()?;
                }
                let stopped = if activity.is_quiet() {
                    self.stop()?;
                    QuietStop::Stopped
                } else {
                    QuietStop::Busy(activity)
                };
                let _ = reply.send(stopped);
                Ok(())
            }
            Command::AccountChanged(id) => self.publish_account(id),
            Command::AskSecret {
                key,
                label,
                account,
                plan,
                run,
                reply,
            } => self.ask_secret(key, label, account, &plan, Waiter { run, reply }),
            Command::TaskDone { run, outcome } => self.task_done(run, &outcome),
            Command::InspectTap { run, tap } => {
                self.attempts.set_tap(run, tap);
                Ok(())
            }
            Command::TestDone { run, result } => {
                self.test_done(run, result);
                Ok(())
            }
            Command::PreflightDone { run, error } => {
                self.drain_events();
                self.end_asks(run);
                self.attempts.end(run);
                self.count_running();
                self.hub
                    .publish(|seq| ApiEvent::PreflightDone { seq, error });
                Ok(())
            }
        }
    }

    fn task_done(&mut self, run: u32, outcome: &TaskOutcome) -> Result<(), ProjectError> {
        self.drain_events();
        self.end_asks(run);
        let Some(Job::Task(task)) = self.attempts.end(run) else {
            return Ok(());
        };
        self.running.finish(task.account);
        self.count_running();
        if outcome
            .run
            .error
            .as_ref()
            .is_some_and(|error| !matches!(error, Error::Cancelled))
        {
            self.totals.failed = self.totals.failed.saturating_add(1);
        }
        let refusals_stop = self.record_refusals(&task, outcome);
        let recorded = self
            .scheduler
            .finished(&task, outcome, self.plan.admission(&self.dir));
        let mut view = OutcomeView::from_outcome(&outcome.run);
        if let Ok(Finished {
            retry: Some(retry), ..
        }) = &recorded
        {
            view.retry = Some(RetryView {
                kind: task.kind,
                number: retry.number,
                of: retry.of,
                at: retry.at,
            });
        }
        self.hub.publish(|seq| ApiEvent::Finished {
            seq,
            id: task.account,
            task: task.id,
            outcome: Box::new(view),
        });
        let Finished {
            mut followed,
            retargeted: Retargeted { changed, refused },
            ..
        } = recorded?;
        for loss in refused {
            self.warning(loss.detail);
        }
        if !changed.is_empty() {
            followed.extend(changed);
            followed.sort_unstable();
            followed.dedup();
        }
        self.publish_accounts(&followed, Publish::PerAccount)?;
        if let Some(id) = task.account {
            self.views.refresh(&self.reader, id)?;
            if let Some(view) = self.views.set_phase(&self.reader, id, None)? {
                self.hub.publish(|seq| view.event(seq, id));
            }
            self.enforce_holds(Some(id));
        }
        if refusals_stop? {
            self.stop()?;
        }
        if self.finished_project(&task)? {
            self.stop_as(Stopping::Finished)?;
        }
        Ok(())
    }

    fn finished_project(&self, task: &Task) -> Result<bool, ProjectError> {
        Ok(matches!(task.kind, TaskKind::Finish { .. })
            && finished_at(&self.reader, OffsetDateTime::now_utc())?.is_some())
    }

    fn count_running(&mut self) {
        self.totals.running = u64::try_from(self.attempts.len()).unwrap_or(u64::MAX);
    }

    fn flush_totals(&mut self) {
        if self.totals != self.published {
            self.published = self.totals;
            let totals = Box::new(self.totals);
            self.hub.publish(|seq| ApiEvent::Totals { seq, totals });
        }
    }

    fn set_status(&mut self, state: RunnerState) {
        self.status = state;
        self.hub.publish(|seq| ApiEvent::Runner { seq, state });
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        if thread::panicking() {
            self.cancel.drain();
            self.set_status(RunnerState::Stopped);
        }
    }
}

impl Command {
    fn task_panicked(run: u32) -> Command {
        Command::TaskDone {
            run,
            outcome: Box::new(TaskOutcome::panicked()),
        }
    }

    fn preflight_panicked(run: u32) -> Command {
        Command::PreflightDone {
            run,
            error: Some(Box::new(ApiError::new(
                ApiErrorKind::Internal,
                Msg::ErrorEngine,
                Box::new([Arg::Text("pre-flight stopped unexpectedly".into())]),
            ))),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/runner/dispatch/tests.rs"]
mod tests;
