/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, mem, thread};

use ratatui::crossterm::event::KeyEvent;
use vandelay_migrate::flow::api::{ApiError, ApiErrorKind, Request};
use vandelay_migrate::flow::backend::Backend;
use vandelay_migrate::flow::event::ApiEvent;
use vandelay_migrate::flow::msg::Msg as FlowMsg;
use vandelay_migrate::runner::{Ending, QuietStop, Runner};
use vandelay_migrate::secrets::VaultFile;
use zeroize::Zeroizing;

use crate::exec::Slot;
use crate::hold::{HELD_PATIENCE, Hold, Resolved};
use crate::job::{EmbedSecret, Job};
use crate::keymap::matches;
use crate::msg::{Effect, Effects};
use crate::screens::dialog::bulk::Bulk;
use crate::screens::dialog::choice::Choice;
use crate::screens::dialog::confirm::Confirm;
use crate::screens::dialog::downloads::Downloads;
use crate::screens::dialog::prompt::Prompt;
use crate::screens::dialog::{Answer, QUIT_KEY, Quit, QuitAction, Unlock};
use crate::screens::step::Then;
use crate::text::LOCALE;
use crate::theme::Level;

use super::tables::TableEmbed;
use super::watch::Notice;
use super::{App, Screen};
use crate::job::JobOutput;
use crate::launch::Opening;
use vandelay_migrate::flow::api::Response;

const PASSPHRASE_ENV: &str = "VANDELAY_SECRETS_PASSPHRASE";
pub(super) const RECONNECTING: &str = "the project's runner stopped; looking for it again";
const MAYBE_APPLIED: &str = "the project's runner stopped; the last request may not have been applied; looking for it again";
pub(super) const STARTING: &str = "starting the project's runner";
const UNREACHABLE: &str = "cannot reach the project's runner; retrying";
const REFRESH_INTERVAL: Duration = Duration::from_millis(300);
const BACKOFF_FIRST: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(5);
const UNREACHABLE_AFTER: u32 = 3;
pub(super) const IN_USE: &str = "the project is in use by another vandelay process: read only";
const NO_PASSPHRASE: &str = "not sent, the runner's passphrase is needed: press again when done";
const STOPPED_WITH_WORK: &str = "the runner stopped with work left; it resumes on the next start (the TUI, `vandelay serve` or `vandelay migrate run`)";
const RUNNER_LEFT: &str =
    "the project's runner stopped when you left; opening the project starts it again";
const STOPPED_UNSETTLED: &str = "the runner was stopped before it settled; any work left resumes on the next start (the TUI, `vandelay serve` or `vandelay migrate run`)";

pub enum Dialog {
    Unlock(Unlock),
    Quit(Quit),
    Confirm(Confirm),
    Bulk(Bulk),
    Choice(Choice),
    Prompt(Prompt),
    Downloads(Downloads),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Embed {
    Asked,
    Unavailable,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leave {
    Quit,
    Back,
}

pub struct Pending {
    pub request: Request,
    pub then: Option<Then>,
}

#[derive(Default)]
pub struct Refresh {
    owed: bool,
    inflight: bool,
    last: Option<Instant>,
}

impl Refresh {
    pub fn deadline(&self) -> Option<Instant> {
        if !self.owed || self.inflight {
            return None;
        }
        self.last.map(|at| at + REFRESH_INTERVAL)
    }

    pub fn settled(&mut self) {
        self.inflight = false;
    }
}

impl App {
    pub(super) fn send(&mut self, request: Request, then: Option<Then>, fx: &mut Effects) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        if project.hold() == Hold::Held {
            project.request(then);
            self.pending = Some(Pending { request, then });
            self.resolve(Duration::ZERO, fx);
            return;
        }
        self.dispatch(Pending { request, then }, fx);
    }

    pub(super) fn dispatch(&mut self, pending: Pending, fx: &mut Effects) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        let Pending { request, then } = pending;
        project.request(then);
        self.last = (!matches!(
            request,
            Request::ProvideSecret { .. } | Request::Unlock { .. }
        ))
        .then(|| Pending {
            request: request.clone(),
            then,
        });
        self.slots.bump(Slot::Refresh);
        self.refresh.owed |= mem::take(&mut self.refresh.inflight);
        let ticket = self.slots.start(Slot::Step);
        self.acting = matches!(request, Request::Action { .. }).then_some(ticket);
        fx.spawn(
            ticket,
            Job::Request {
                backend: Arc::clone(project.backend()),
                actor: Arc::clone(&self.actor),
                request: Box::new(request),
            },
        );
    }

    fn resolve(&mut self, patience: Duration, fx: &mut Effects) {
        self.resolve_after(patience, Duration::ZERO, fx);
    }

    fn resolve_after(&mut self, patience: Duration, delay: Duration, fx: &mut Effects) {
        let Screen::Project(project) = &self.screen else {
            return;
        };
        let ticket = self.slots.start(Slot::Resolve);
        fx.spawn(
            ticket,
            Job::Resolve {
                dir: project.entry().dir.clone(),
                root: self.root.clone(),
                patience,
                delay,
            },
        );
    }

    fn refresh(&mut self, fx: &mut Effects, now: Instant) {
        self.refresh.owed = true;
        self.flush_refresh(fx, now);
    }

    fn refresh_blocked(&self) -> bool {
        self.leaving.is_some()
            || !matches!(&self.screen, Screen::Project(project) if !project.is_loading())
    }

    pub(super) fn refresh_deadline(&self) -> Option<Instant> {
        self.refresh.deadline().filter(|_| !self.refresh_blocked())
    }

    pub(super) fn flush_refresh(&mut self, fx: &mut Effects, now: Instant) {
        if !self.refresh.owed
            || self.refresh.inflight
            || self.refresh_blocked()
            || self.refresh.deadline().is_some_and(|at| now < at)
        {
            return;
        }
        let Screen::Project(project) = &self.screen else {
            return;
        };
        self.refresh.owed = false;
        let Some(request) = project.refresh_request() else {
            return;
        };
        self.refresh.inflight = true;
        self.refresh.last = Some(now);
        let ticket = self.slots.start(Slot::Refresh);
        fx.spawn(
            ticket,
            Job::Request {
                backend: Arc::clone(project.backend()),
                actor: Arc::clone(&self.actor),
                request: Box::new(request),
            },
        );
    }

    pub(super) fn answered(&mut self, warnings: &[Box<str>], fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        project.idle();
        self.warned(warnings, fx, now);
    }

    pub(super) fn warned(&mut self, warnings: &[Box<str>], fx: &mut Effects, now: Instant) {
        if let Some((first, rest)) = warnings.split_first() {
            let mut out = String::from(&**first);
            for warning in rest {
                out.push_str("; ");
                out.push_str(warning);
            }
            self.flash.set(Level::Warn, out, now);
        }
        self.refresh(fx, now);
    }

    pub(super) fn refreshed(&mut self, output: JobOutput) {
        self.refresh.inflight = false;
        if let (JobOutput::Response(Ok(response)), Screen::Project(project)) =
            (output, &mut self.screen)
            && let Response::Step(view) = *response
        {
            project.refreshed(view);
        }
    }

    pub(super) fn subscribe(&mut self, after: Option<u64>, fx: &mut Effects) {
        self.generation = self.generation.wrapping_add(1);
        self.forget_prompts();
        if let Screen::Project(project) = &mut self.screen
            && let Some(subscribe) = project.subscribe(after, self.generation)
        {
            fx.push(Effect::Subscribe(subscribe));
        }
    }

    pub(super) fn discard(&mut self, output: JobOutput, fx: &mut Effects) {
        if let JobOutput::Embedded(Ok(runner)) = output {
            self.retire(runner, fx);
        }
    }

    fn retire(&mut self, runner: Box<Runner>, fx: &mut Effects) {
        let _ = runner.control().stop();
        let ticket = self.slots.start(Slot::Retire);
        self.slots.bump(Slot::Retire);
        fx.spawn(ticket, Job::Join(runner));
    }

    pub fn release(&mut self) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        let Some(runner) = project.take_runner() else {
            return;
        };
        let _ = runner.control().stop();
        let _ = thread::Builder::new()
            .name("tui-release".into())
            .spawn(move || drop(runner));
    }

    pub(super) fn refused(&mut self, error: &ApiError, fx: &mut Effects, now: Instant) -> bool {
        let Screen::Project(project) = &mut self.screen else {
            return false;
        };
        match (project.hold(), error.msg, error.kind) {
            (Hold::Free(vault), FlowMsg::ErrorNeedsRunner, _) => {
                self.pending = self.last.take();
                let embed = self.start_embed(vault, fx, now);
                if embed != Embed::Asked
                    && let Screen::Project(project) = &mut self.screen
                {
                    project.failed();
                }
                if embed == Embed::Unavailable {
                    self.pending = None;
                    self.flash.set(Level::Warn, NO_PASSPHRASE, now);
                }
                true
            }
            (Hold::Free(_), _, ApiErrorKind::Busy) => {
                self.pending = self.last.take();
                self.resolve(Duration::ZERO, fx);
                true
            }
            (Hold::Held, FlowMsg::ErrorNeedsRunner, _) | (Hold::Held, _, ApiErrorKind::Busy) => {
                self.last = None;
                project.failed();
                self.flash.set(Level::Warn, IN_USE, now);
                true
            }
            _ if let Some(confirmation) = error.confirmation() => {
                self.ask_confirm(confirmation, now)
            }
            _ => false,
        }
    }

    pub(super) fn lost(&mut self, fx: &mut Effects, now: Instant) {
        if let Screen::Project(project) = &mut self.screen {
            project.failed();
        }
        if self.leaving.is_some() {
            return;
        }
        let last = self.last.take();
        let replayed = last
            .as_ref()
            .is_none_or(|last| matches!(last.request, Request::Step { .. }));
        self.pending = last.filter(|_| replayed);
        let notice = if replayed {
            RECONNECTING
        } else {
            MAYBE_APPLIED
        };
        self.flash.set(Level::Warn, notice, now);
        self.after_runner(fx, now);
    }

    fn after_runner(&mut self, fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        if let Some(runner) = project.take_runner() {
            self.join(runner, fx);
            return;
        }
        self.attach_failures = self.attach_failures.saturating_add(1);
        if self.attach_failures == UNREACHABLE_AFTER {
            self.flash.set(Level::Warn, UNREACHABLE, now);
        }
        let delay = match self.attach_failures.checked_sub(2) {
            None => Duration::ZERO,
            Some(doublings) => BACKOFF_FIRST
                .saturating_mul(1 << doublings.min(5))
                .min(BACKOFF_MAX),
        };
        self.resolve_after(HELD_PATIENCE, delay, fx);
    }

    fn stream_gone(&mut self, subscribed: bool, fx: &mut Effects, now: Instant) {
        let embedded = matches!(&self.screen, Screen::Project(project) if project.has_runner());
        if embedded && subscribed {
            self.subscribe(None, fx);
        } else {
            self.after_runner(fx, now);
        }
    }

    fn project_finished(&self) -> bool {
        let Screen::Project(project) = &self.screen else {
            return false;
        };
        match &**project.backend() {
            Backend::Session(session) => session.finished().unwrap_or(false),
            Backend::Control(_) => false,
        }
    }

    fn mark_finished(&mut self) {
        self.table_embed = TableEmbed::Declined;
        self.refresh.owed = true;
        if let Screen::Project(project) = &mut self.screen {
            project.mark_finished();
        }
    }

    pub(super) fn start_embed(
        &mut self,
        vault: VaultFile,
        fx: &mut Effects,
        now: Instant,
    ) -> Embed {
        if self.embedding || matches!(self.dialog, Some(Dialog::Unlock(_))) {
            return Embed::Asked;
        }
        if self.dialog.is_some() {
            return Embed::Unavailable;
        }
        if self.project_finished() {
            self.pending = None;
            self.mark_finished();
            self.flash
                .set(Level::Info, FlowMsg::ErrorProjectFinished.text(LOCALE), now);
            return Embed::Finished;
        }
        let secret = match (&self.key_file, env::var(PASSPHRASE_ENV)) {
            (Some(path), _) => EmbedSecret::KeyFile(path.clone()),
            (None, Ok(passphrase)) if !passphrase.is_empty() => EmbedSecret::Passphrase {
                repeat: Some(Zeroizing::new(passphrase.clone())),
                passphrase: Zeroizing::new(passphrase),
            },
            (None, _) if self.keys_are_taken() => return Embed::Unavailable,
            (None, _) => {
                self.dialog = Some(Dialog::Unlock(Unlock::new(vault)));
                return Embed::Asked;
            }
        };
        self.flash.set(Level::Info, STARTING, now);
        self.embed(secret, fx);
        Embed::Asked
    }

    fn embed(&mut self, secret: EmbedSecret, fx: &mut Effects) {
        let Screen::Project(project) = &self.screen else {
            return;
        };
        self.embedding = true;
        let ticket = self.slots.start(Slot::Runner);
        fx.spawn(
            ticket,
            Job::Embed {
                dir: project.entry().dir.clone(),
                secret,
                actor: Arc::clone(&self.actor),
                backend: Arc::clone(project.backend()),
            },
        );
    }

    pub(super) fn embedded(
        &mut self,
        result: Result<Box<Runner>, Box<ApiError>>,
        fx: &mut Effects,
        now: Instant,
    ) {
        self.embedding = false;
        let Screen::Project(project) = &mut self.screen else {
            if let Ok(runner) = result {
                self.retire(runner, fx);
            }
            return;
        };
        let error = match result {
            Ok(runner) => {
                if matches!(self.dialog, Some(Dialog::Unlock(_))) {
                    self.dialog = None;
                }
                project.idle();
                let first = project.embed(runner);
                self.subscribe(Some(first), fx);
                self.replay(fx);
                return;
            }
            Err(error) => error,
        };
        let out = error.msg.render(LOCALE, &error.args);
        match (&mut self.dialog, error.msg, error.kind) {
            (dialog, _, ApiErrorKind::Busy) => {
                if matches!(dialog, Some(Dialog::Unlock(_))) {
                    *dialog = None;
                }
                self.flash.set(Level::Warn, out, now);
                self.resolve(HELD_PATIENCE, fx);
            }
            (Some(Dialog::Unlock(_)), FlowMsg::UiPassphraseMismatch, _) => {
                let mut unlock = Unlock::new(VaultFile::Missing);
                unlock.failed(out);
                self.dialog = Some(Dialog::Unlock(unlock));
            }
            (Some(Dialog::Unlock(unlock)), ..) => unlock.failed(out),
            _ => {
                self.pending = None;
                project.failed();
                self.flash.set(Level::Error, out, now);
            }
        }
    }

    pub(super) fn resolved(&mut self, resolved: Resolved, fx: &mut Effects) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        project.failed();
        let attached = resolved.hold.runs();
        let gone = project.hold().runs() && !attached;
        if gone {
            self.table_embed.runner_gone();
        }
        project.link(resolved);
        if attached {
            self.subscribe(None, fx);
        } else {
            self.forget_prompts();
        }
        if gone && self.project_finished() {
            self.mark_finished();
        }
        self.replay(fx);
    }

    fn replay(&mut self, fx: &mut Effects) {
        match self.pending.take() {
            Some(pending) => self.dispatch(pending, fx),
            None => self.refresh.owed = true,
        }
    }

    pub(super) fn dialog_key(&mut self, event: KeyEvent, fx: &mut Effects) -> bool {
        match &mut self.dialog {
            None => false,
            Some(Dialog::Unlock(unlock)) => match unlock.handle(event) {
                Answer::Submit { passphrase, repeat } => {
                    self.embed(EmbedSecret::Passphrase { passphrase, repeat }, fx);
                    true
                }
                Answer::Cancel => {
                    self.dialog = None;
                    self.pending = None;
                    self.table_embed = TableEmbed::Declined;
                    self.refresh.owed = true;
                    if let Screen::Project(project) = &mut self.screen {
                        project.failed();
                    }
                    true
                }
                Answer::Consumed => true,
                Answer::Ignored => false,
            },
            Some(
                Dialog::Confirm(_) | Dialog::Bulk(_) | Dialog::Choice(_) | Dialog::Downloads(_),
            ) if matches(QUIT_KEY, event) => false,
            Some(
                Dialog::Confirm(_)
                | Dialog::Bulk(_)
                | Dialog::Choice(_)
                | Dialog::Prompt(_)
                | Dialog::Downloads(_),
            ) => self.action_key(event, fx),
            Some(Dialog::Quit(quit)) => {
                match quit.handle(event) {
                    Some(QuitAction::Confirm) => self.drain(fx),
                    Some(QuitAction::Cancel) => {
                        self.dialog = None;
                        self.leaving = None;
                        if matches!(&self.screen, Screen::Project(project) if project.hold().runs() && !project.has_stream())
                        {
                            self.stream_gone(true, fx, Instant::now());
                        }
                    }
                    None => {}
                }
                true
            }
        }
    }

    pub(super) fn dialog_paste(&mut self, text: &str) -> bool {
        match &mut self.dialog {
            Some(Dialog::Unlock(unlock)) => {
                unlock.paste(text);
                true
            }
            Some(Dialog::Prompt(prompt)) => {
                prompt.paste(text);
                true
            }
            Some(Dialog::Downloads(downloads)) => {
                downloads.paste(text);
                true
            }
            Some(Dialog::Quit(_) | Dialog::Confirm(_) | Dialog::Bulk(_) | Dialog::Choice(_)) => {
                true
            }
            None => false,
        }
    }

    pub(super) fn leave(&mut self, leave: Leave, fx: &mut Effects) -> bool {
        if self.leaving.is_some() {
            if leave == Leave::Quit {
                self.farewell = Some(STOPPED_UNSETTLED.into());
                fx.push(Effect::Quit);
            }
            return true;
        }
        let Screen::Project(project) = &mut self.screen else {
            return false;
        };
        if let Some(local) = project.local() {
            self.leaving = Some(leave);
            let ticket = self.slots.start(Slot::Runner);
            fx.spawn(ticket, Job::QuietStop(local));
            return true;
        }
        if leave == Leave::Quit {
            self.say_farewell();
        }
        false
    }

    pub(super) fn say_farewell(&mut self) {
        let Screen::Project(project) = &self.screen else {
            return;
        };
        let mut farewell = String::new();
        if project.hold().write_farewell(&mut farewell) {
            self.farewell = Some(farewell.into_boxed_str());
        }
    }

    pub(super) fn quiet_stopped(
        &mut self,
        result: Result<QuietStop, Box<ApiError>>,
        fx: &mut Effects,
    ) {
        match result {
            Ok(QuietStop::Busy(activity)) => {
                self.dialog = Some(Dialog::Quit(Quit::new(activity)));
            }
            Ok(QuietStop::Stopped) | Err(_) => self.stopping(fx),
        }
    }

    fn drain(&mut self, fx: &mut Effects) {
        self.dialog = None;
        if let Screen::Project(project) = &self.screen
            && let Some(local) = project.local()
        {
            let _ = local.stop();
        }
        self.stopping(fx);
    }

    fn stopping(&mut self, fx: &mut Effects) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        project.set_draining(true);
        if let Some(runner) = project.take_runner() {
            self.join(runner, fx);
        }
        self.forget_prompts();
    }

    fn join(&mut self, runner: Box<Runner>, fx: &mut Effects) {
        let ticket = self.slots.start(Slot::Runner);
        fx.spawn(ticket, Job::Join(runner));
    }

    pub(super) fn joined(
        &mut self,
        result: Result<Ending, Box<ApiError>>,
        fx: &mut Effects,
        now: Instant,
    ) {
        let leaving = match self.leaving.take() {
            Some(Leave::Back) if matches!(self.opening, Opening::Project(_)) => Some(Leave::Quit),
            leaving => leaving,
        };
        if let Screen::Project(project) = &mut self.screen {
            project.set_draining(false);
        }
        match (result, leaving) {
            (Ok(Ending::StoppedWithWork), Some(Leave::Quit)) => {
                self.farewell = Some(STOPPED_WITH_WORK.into());
            }
            (Err(error), Some(Leave::Quit)) => {
                let out = error.msg.render(LOCALE, &error.args);
                self.farewell = Some(out.into_boxed_str());
            }
            (Ok(Ending::StoppedWithWork), _) => {
                self.flash.set(Level::Warn, STOPPED_WITH_WORK, now);
            }
            (Err(error), _) => {
                let out = error.msg.render(LOCALE, &error.args);
                self.flash.pin(Level::Error, out);
            }
            (Ok(Ending::Settled), _) => {}
        }
        match leaving {
            Some(Leave::Quit) => fx.push(Effect::Quit),
            Some(Leave::Back) => {
                self.go_back(fx, now);
                let warned = self
                    .flash
                    .get()
                    .is_some_and(|flash| matches!(flash.level, Level::Warn | Level::Error));
                if !warned {
                    self.flash.set(Level::Info, RUNNER_LEFT, now);
                }
            }
            None => self.resolve(HELD_PATIENCE, fx),
        }
    }

    pub(super) fn stream(
        &mut self,
        generation: u32,
        event: ApiEvent,
        fx: &mut Effects,
        now: Instant,
    ) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        if !project.streams(generation) {
            return;
        }
        project.applied(event.seq());
        project.stream(&event);
        self.attach_failures = 0;
        match event {
            ApiEvent::Runner { state, .. } => {
                project.set_state(state);
                self.refresh(fx, now);
            }
            ApiEvent::Finished { task, outcome, .. } => {
                self.finished(task, &outcome, now);
                self.refresh(fx, now);
            }
            ApiEvent::PreflightDone { error, .. } => {
                if let Some(notice) = Notice::preflight(error.as_deref()) {
                    self.notify(notice, now);
                }
                self.refresh(fx, now);
            }
            ApiEvent::Resync { .. } | ApiEvent::Account { .. } => self.refresh(fx, now),
            ApiEvent::Prompt { prompt, .. } => self.prompted(*prompt),
            ApiEvent::PromptClosed { id, .. } => self.prompt_closed(id),
            ApiEvent::Progress { .. }
            | ApiEvent::Totals { .. }
            | ApiEvent::Log { .. }
            | ApiEvent::Alert { .. } => {}
        }
    }

    pub(super) fn subscribed(&mut self, generation: u32, seq: u64, fx: &mut Effects, now: Instant) {
        if let Screen::Project(project) = &mut self.screen
            && project.streams(generation)
        {
            project.subscribed(seq);
            self.refresh(fx, now);
        }
    }

    pub(super) fn stream_ended(&mut self, generation: u32, fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        if !project.streams(generation) {
            return;
        }
        let subscribed = project.ended();
        if self.leaving.is_none() {
            self.stream_gone(subscribed, fx, now);
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/app/runner/tests.rs"]
mod tests;
