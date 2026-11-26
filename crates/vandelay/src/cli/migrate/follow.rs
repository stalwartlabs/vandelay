/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use time::OffsetDateTime;
use vandelay_engine::error::ExitStatus;
use vandelay_migrate::control::{Control, EventFilter, RemoteControl};
use vandelay_migrate::flow::api::{ActionOn, Actor, Request, Response};
use vandelay_migrate::flow::event::{ApiEvent, PromptView};
use vandelay_migrate::flow::id::ActionId;
use vandelay_migrate::flow::table::SelectionRef;
use vandelay_migrate::jobs::{AccountId, FailureKind, TaskId, TaskKind};
use vandelay_migrate::project::{ProjectDir, ProjectError};
use vandelay_migrate::runner::{Leftover, Subscription};
use vandelay_migrate::scheduler::{AttemptMark, TaskWait, TaskWatch};
use vandelay_migrate::state::audit::{AuditMark, PipelineStop};

use super::super::interrupt::{Interrupt, Target};
use super::exec::{
    Console, Failed, NOTHING_TO_RUN, ProjectCli, Prompted, RESOLVE_ATTEMPTS, STOPPED_WITH_WORK,
    Terminal, Tested, answer_prompt, partial_copies, requested, unattended_failure, waiting, worse,
};
use super::render;

const FOLLOWING: &str = "following its tasks; Ctrl-C detaches and leaves them running";
const SWEEP: Duration = Duration::from_secs(2);
const CATCH_UP: Duration = Duration::from_secs(5);
const RESOLVE_PAUSE: Duration = Duration::from_millis(250);
const UNANSWERED_REMOTE: &str = "the prompt stays open while a TUI or web UI is attached to the runner; otherwise the runner fails the waiting work as unattended after a short grace; rerun with the secret as an env: or file: reference, or from a terminal, to continue";
const PREFLIGHT_LOST: &str =
    "the pre-flight result was lost with the runner's event stream; see the pre-flight step";

pub(super) enum Sent {
    Answered(ExitStatus),
    Closed,
}

impl ProjectCli {
    pub(super) fn sent<R: BufRead, W: Write>(
        &self,
        control: &RemoteControl,
        request: &mut Request,
        mut console: Console<R, W>,
    ) -> Result<Sent, Failed> {
        if request.action() == Some(ActionId::Stop) {
            return match control.request(&self.actor, request.clone()) {
                Err(ProjectError::RunnerClosed) => Ok(Sent::Closed),
                Ok(Response::Error(error)) => Err(Failed::Api(*error)),
                Ok(response) => Ok(Sent::Answered(Tested::of(request).print(&response))),
                Err(error) => Err(error.into()),
            };
        }
        let mut subscription = match control.subscribe(EventFilter::default(), None) {
            Err(ProjectError::RunnerClosed) => return Ok(Sent::Closed),
            subscribed => subscribed?,
        };
        let project = &self.project;
        let watch = TaskWatch::open(project)?;
        let mark = watch.audit_mark()?;
        let attempts = watch.attempt_mark()?;
        let actor = &self.actor;
        let since = OffsetDateTime::now_utc();
        let shared = Control::Remote(control.clone());
        let terminal = console.terminal;
        let response = loop {
            let error = match requested(&shared, &subscription, actor, request.clone(), terminal) {
                Err(ProjectError::RunnerClosed) => return Ok(Sent::Closed),
                Ok(None) => return Ok(Sent::Answered(ExitStatus::Usage)),
                Ok(Some(Response::Error(error))) => error,
                Ok(Some(answered)) => break answered,
                Err(error) => return Err(error.into()),
            };
            let Some(confirmation) = error.confirmation() else {
                return Err(Failed::Api(*error));
            };
            request.set_confirm(console.confirm(request, &error, confirmation)?);
        };
        drop(console);
        let Response::Accepted {
            mut tasks,
            accounts,
        } = response
        else {
            return Ok(Sent::Answered(Tested::of(request).print(&response)));
        };
        let mut out = String::new();
        for task in &tasks {
            let _ = writeln!(out, "{task}");
        }
        print!("{out}");
        eprintln!(
            "sent to the {} runner (pid {}) that holds this project; {FOLLOWING}",
            control.mode().name(),
            control.pid()
        );
        let holder = Arc::new(Mutex::new(detached(control)));
        Interrupt::install(Target::Detach(Arc::clone(&holder)));
        let (action, on) = match request {
            Request::Action { action, on, .. } => (Some(*action), Some(&*on)),
            _ => (None, None),
        };
        tasks.sort_unstable();
        let mut accounts = accounts.into_vec();
        accounts.sort_unstable();
        let pipeline = matches!(action, Some(ActionId::Run | ActionId::Pipeline));
        let stops = if pipeline {
            on.map_or(Stops::Every, Stops::of)
        } else {
            Stops::RefusedLogins
        };
        let every = stops == Stops::Every;
        let preflight = if action == Some(ActionId::Preflight) {
            Preflight::Awaited
        } else {
            Preflight::NotOurs
        };
        let filter = if every {
            EventFilter::default()
        } else {
            EventFilter {
                accounts: Some(accounts.clone().into_boxed_slice()),
            }
        };
        let seq = subscription.seq();
        if filter.accounts.is_some() {
            match control.subscribe(filter.clone(), Some(seq)) {
                Ok(filtered) => subscription = filtered,
                Err(ProjectError::RunnerClosed | ProjectError::RunnerLost) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut follow = Follow {
            project,
            watch,
            tasks: &tasks,
            accounts: &accounts,
            every,
            stops,
            mark,
            pipeline,
            attempts: pipeline.then_some(attempts),
            filter,
            resubscribed: false,
            pending: BTreeMap::new(),
            seen: BTreeSet::new(),
            found: Vec::new(),
            preflight,
            seq,
            asked: Vec::new(),
            terminal,
        };
        let ended = follow.run(subscription, control.clone(), &holder, actor)?;
        let status = match ended {
            Ended::Unanswerable => {
                eprintln!("{UNANSWERED_REMOTE}");
                return Ok(Sent::Answered(ExitStatus::Usage));
            }
            Ended::PreflightLost => {
                eprintln!("{PREFLIGHT_LOST}");
                return Ok(Sent::Answered(ExitStatus::Interrupted));
            }
            Ended::Settled | Ended::Stopped => {
                if let Preflight::Done(_) = follow.preflight {
                    self.print_preflight(since);
                }
                follow.status(ended, action)?
            }
        };
        Ok(Sent::Answered(status))
    }
}

fn detached(control: &RemoteControl) -> Box<str> {
    format!(
        "detached: the work continues in the {} runner (pid {}); stop it with `vandelay migrate stop`",
        control.mode().name(),
        control.pid()
    )
    .into_boxed_str()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preflight {
    NotOurs,
    Awaited,
    Done(ExitStatus),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ended {
    Settled,
    Stopped,
    Unanswerable,
    PreflightLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stops {
    Every,
    AccountLess,
    RefusedLogins,
}

impl Stops {
    pub(super) fn of(on: &ActionOn) -> Self {
        match on {
            ActionOn::Accounts(SelectionRef::Accounts(_) | SelectionRef::Addresses(_)) => {
                Stops::AccountLess
            }
            ActionOn::Accounts(SelectionRef::Selection(_) | SelectionRef::All)
            | ActionOn::Domain(_)
            | ActionOn::Project => Stops::Every,
        }
    }

    fn admits(self, stop: &PipelineStop) -> bool {
        match self {
            Stops::Every => true,
            Stops::AccountLess => account_less(stop.stage) || refused_logins(stop),
            Stops::RefusedLogins => refused_logins(stop),
        }
    }

    pub(super) fn exit_status(self, stops: &[PipelineStop]) -> ExitStatus {
        stops
            .iter()
            .find(|stop| self.admits(stop))
            .map_or(ExitStatus::Ok, PipelineStop::exit_status)
    }

    pub(super) fn report(self, stops: &[PipelineStop], out: &mut String) -> ExitStatus {
        for stop in stops.iter().filter(|stop| self.admits(stop)) {
            let _ = writeln!(
                out,
                "the pipeline stopped at {}: {}",
                stop.stage.name(),
                stop.error
            );
        }
        self.exit_status(stops)
    }
}

fn refused_logins(stop: &PipelineStop) -> bool {
    stop.kind == FailureKind::Connection && !account_less(stop.stage)
}

const fn account_less(stage: TaskKind) -> bool {
    match stage {
        TaskKind::Discover
        | TaskKind::Preflight
        | TaskKind::Provision
        | TaskKind::Finish { .. } => true,
        TaskKind::Archive
        | TaskKind::Export { .. }
        | TaskKind::Switch
        | TaskKind::CatchUp
        | TaskKind::Verify { .. } => false,
    }
}

struct Follow<'a> {
    project: &'a ProjectDir,
    watch: TaskWatch,
    tasks: &'a [TaskId],
    accounts: &'a [AccountId],
    every: bool,
    stops: Stops,
    mark: AuditMark,
    pipeline: bool,
    attempts: Option<AttemptMark>,
    filter: EventFilter,
    resubscribed: bool,
    pending: BTreeMap<Option<AccountId>, Vec<TaskId>>,
    seen: BTreeSet<TaskId>,
    found: Vec<(TaskId, Option<AccountId>)>,
    preflight: Preflight,
    seq: u64,
    asked: Vec<(u32, u64)>,
    terminal: Terminal,
}

impl Follow<'_> {
    fn run(
        &mut self,
        mut subscription: Subscription,
        mut control: RemoteControl,
        holder: &Mutex<Box<str>>,
        actor: &Actor,
    ) -> Result<Ended, Failed> {
        self.start()?;
        let mut sweep_at = Instant::now() + SWEEP;
        let mut out = String::new();
        loop {
            if self.settled() {
                self.drain(&subscription, &control, &mut out);
                return Ok(Ended::Settled);
            }
            let wait = sweep_at.saturating_duration_since(Instant::now());
            match subscription.events().recv_timeout(wait) {
                Ok(event) => {
                    self.seq = self.seq.max(event.seq());
                    let ended = self.on_event(&event, &control, actor, &mut out)?;
                    self.resubscribed = false;
                    if let Some(ended) = ended {
                        return Ok(ended);
                    }
                }
                Err(error) if error.is_timeout() => {}
                Err(_) => {
                    self.sweep()?;
                    if self.settled() {
                        continue;
                    }
                    let Some((remote, resubscribed)) = self.resolve(holder)? else {
                        return Ok(Ended::Stopped);
                    };
                    if remote.pid() != control.pid() && self.preflight == Preflight::Awaited {
                        return Ok(Ended::PreflightLost);
                    }
                    control = remote;
                    subscription = resubscribed;
                    self.resubscribed = true;
                    self.sweep()?;
                    sweep_at = Instant::now() + SWEEP;
                }
            }
            if Instant::now() >= sweep_at {
                self.sweep()?;
                sweep_at = Instant::now() + SWEEP;
            }
        }
    }

    fn settled(&self) -> bool {
        self.pending.is_empty() && self.preflight != Preflight::Awaited
    }

    fn start(&mut self) -> Result<(), Failed> {
        for &task in self.tasks {
            self.seen.insert(task);
            if let TaskWait::Pending(account) = self.watch.wait(task)? {
                self.pending.entry(account).or_default().push(task);
            }
        }
        self.scan(None)
    }

    fn scan(&mut self, account: Option<AccountId>) -> Result<(), Failed> {
        if !self.pipeline || !self.own(account) {
            return Ok(());
        }
        self.found.clear();
        self.watch.open_pipeline(account, &mut self.found)?;
        for &(task, account) in &self.found {
            if !self.seen.contains(&task)
                && self.own(account)
                && let TaskWait::Pending(account) = self.watch.wait(task)?
            {
                self.seen.insert(task);
                self.pending.entry(account).or_default().push(task);
            }
        }
        Ok(())
    }

    fn sweep(&mut self) -> Result<(), Failed> {
        let mut failed = None;
        self.pending.retain(|_, tasks| {
            retain_pending(&self.watch, tasks, &mut failed);
            !tasks.is_empty()
        });
        if let Some(error) = failed {
            return Err(error.into());
        }
        self.scan(None)
    }

    fn recheck(&mut self, account: Option<AccountId>) -> Result<(), Failed> {
        let Some(tasks) = self.pending.get_mut(&account) else {
            return Ok(());
        };
        let mut failed = None;
        retain_pending(&self.watch, tasks, &mut failed);
        if tasks.is_empty() {
            self.pending.remove(&account);
        }
        failed.map_or(Ok(()), |error| Err(error.into()))
    }

    fn own(&self, account: Option<AccountId>) -> bool {
        account.is_none_or(|account| self.covers(account))
    }

    fn covers(&self, account: AccountId) -> bool {
        self.every || self.accounts.binary_search(&account).is_ok()
    }

    fn on_event(
        &mut self,
        event: &ApiEvent,
        control: &RemoteControl,
        actor: &Actor,
        out: &mut String,
    ) -> Result<Option<Ended>, Failed> {
        let shown = match event {
            ApiEvent::Finished { id, .. } => {
                self.recheck(*id)?;
                self.scan(*id)?;
                self.listed(event)
            }
            ApiEvent::Account { id, .. } => {
                self.recheck(Some(*id))?;
                self.scan(Some(*id))?;
                self.listed(event)
            }
            ApiEvent::PreflightDone { error, .. } => {
                let ours = self.preflight == Preflight::Awaited;
                if ours {
                    self.preflight = Preflight::Done(
                        error
                            .as_ref()
                            .map_or(ExitStatus::Ok, |error| error.kind.exit_status()),
                    );
                }
                ours
            }
            ApiEvent::Resync { .. } => {
                if self.resubscribed && self.preflight == Preflight::Awaited {
                    return Ok(Some(Ended::PreflightLost));
                }
                self.sweep()?;
                false
            }
            ApiEvent::Prompt { prompt, .. } => {
                return Ok(self
                    .prompted(prompt, control, actor)
                    .then_some(Ended::Unanswerable));
            }
            ApiEvent::Log { .. }
            | ApiEvent::Progress { .. }
            | ApiEvent::Totals { .. }
            | ApiEvent::PromptClosed { .. }
            | ApiEvent::Alert { .. }
            | ApiEvent::Runner { .. } => self.listed(event),
        };
        if shown {
            show(out, event);
        }
        Ok(None)
    }

    fn listed(&self, event: &ApiEvent) -> bool {
        match event {
            ApiEvent::Finished { task, .. } => self.seen.contains(task),
            ApiEvent::Account { id, .. } => self.own(Some(*id)),
            ApiEvent::Log { account, .. } => self.own(*account),
            ApiEvent::PreflightDone { .. }
            | ApiEvent::Resync { .. }
            | ApiEvent::Prompt { .. }
            | ApiEvent::Progress { .. }
            | ApiEvent::Totals { .. }
            | ApiEvent::PromptClosed { .. }
            | ApiEvent::Alert { .. }
            | ApiEvent::Runner { .. } => false,
        }
    }

    fn drain(&mut self, subscription: &Subscription, control: &RemoteControl, out: &mut String) {
        let streamed = subscription.events();
        for event in streamed.try_iter() {
            self.drained(&event, out);
        }
        let caught_up = control.subscribe(EventFilter::default(), Some(self.seq));
        let deadline = Instant::now() + CATCH_UP;
        let mut until = u64::MAX;
        if let Ok(replay) = &caught_up {
            until = replay.seq();
            while self.seq < until
                && let Ok(event) = replay.events().recv_deadline(deadline)
            {
                if self.overflowed(&event, until) {
                    break;
                }
                self.drained(&event, out);
            }
        }
        while self.seq < until
            && Instant::now() < deadline
            && let Ok(event) = streamed.recv_deadline(deadline)
        {
            if event.seq() > self.seq {
                self.drained(&event, out);
            }
        }
    }

    fn overflowed(&self, event: &ApiEvent, until: u64) -> bool {
        matches!(event, ApiEvent::Resync { seq } if *seq == until)
            && self.seq.saturating_add(1) < until
    }

    fn drained(&mut self, event: &ApiEvent, out: &mut String) {
        self.seq = self.seq.max(event.seq());
        if self.listed(event) {
            show(out, event);
        }
    }

    fn prompted(&mut self, prompt: &PromptView, control: &RemoteControl, actor: &Actor) -> bool {
        let key = (control.pid(), prompt.id);
        if !self.own(prompt.account) || self.asked.contains(&key) {
            return false;
        }
        self.asked.push(key);
        let control = Control::Remote(control.clone());
        answer_prompt(prompt, &control, actor, self.terminal) == Prompted::Unanswerable
    }

    fn resolve(
        &self,
        holder: &Mutex<Box<str>>,
    ) -> Result<Option<(RemoteControl, Subscription)>, Failed> {
        for attempt in 0..RESOLVE_ATTEMPTS {
            if attempt > 0 {
                thread::sleep(RESOLVE_PAUSE);
            }
            let Some(remote) = RemoteControl::connect(self.project.root())? else {
                return Ok(None);
            };
            match remote.subscribe(self.filter.clone(), Some(self.seq)) {
                Ok(subscription) => {
                    *holder.lock().unwrap_or_else(PoisonError::into_inner) = detached(&remote);
                    return Ok(Some((remote, subscription)));
                }
                Err(ProjectError::RunnerClosed | ProjectError::RunnerLost) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(None)
    }

    fn status(&self, ended: Ended, action: Option<ActionId>) -> Result<ExitStatus, Failed> {
        let stopped = ended == Ended::Stopped;
        if !stopped && action == Some(ActionId::Run) && self.seen.is_empty() {
            println!("{NOTHING_TO_RUN}");
        }
        let preflight = match self.preflight {
            Preflight::Done(status) => status,
            Preflight::NotOurs | Preflight::Awaited => ExitStatus::Ok,
        };
        let mut ended: Vec<TaskId> = self.seen.iter().copied().collect();
        if let Some(mark) = self.attempts {
            ended.extend(self.watch.worked_pipeline(mark)?);
            ended.sort_unstable();
            ended.dedup();
        }
        let mut failed = unattended_failure(self.project, &ended, preflight)?;
        let mut out = String::new();
        let stopped_at = self
            .stops
            .report(&self.watch.pipeline_stops(self.mark)?, &mut out);
        eprint!("{out}");
        out.clear();
        failed = worse(failed, stopped_at);
        if stopped {
            eprintln!("{STOPPED_WITH_WORK}");
        }
        let partial = partial_copies(self.project, &ended)?;
        let touched = (!self.every).then_some(self.accounts);
        let (leftovers, unread) = Leftover::read(self.project, touched)?;
        render::warnings(&mut out, &unread);
        let waiting = waiting(self.project, touched, &leftovers, &partial, &mut out)?;
        eprint!("{out}");
        Ok(if failed != ExitStatus::Ok {
            failed
        } else if stopped {
            ExitStatus::Interrupted
        } else {
            waiting
        })
    }
}

fn show(out: &mut String, event: &ApiEvent) {
    out.clear();
    render::event(out, event);
    eprint!("{out}");
}

fn retain_pending(watch: &TaskWatch, tasks: &mut Vec<TaskId>, failed: &mut Option<ProjectError>) {
    tasks.retain(|&task| match watch.wait(task) {
        Ok(TaskWait::Pending(_)) => true,
        Ok(TaskWait::Settled) => false,
        Err(error) => {
            failed.get_or_insert(error);
            true
        }
    });
}
