/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use time::OffsetDateTime;
use vandelay_engine::logging::Event;

use crate::flow::event::{AlertKind, ApiEvent, ProgressView};
use crate::flow::wire::{PhaseView, TypeKey};
use crate::jobs::{AccountId, Hold, TaskOutcome};
use crate::project::ProjectError;
use crate::runner::Ending;
use crate::runner::attempt::{Job, account_of};
use crate::runner::state::RunnerState;
use crate::scheduler::Task;

use super::{Dispatcher, Stopping, Work};

impl Dispatcher {
    pub(super) fn stop(&mut self) -> Result<(), ProjectError> {
        self.stop_as(Stopping::Requested)
    }

    pub(super) fn stop_as(&mut self, stopping: Stopping) -> Result<(), ProjectError> {
        if self.status != RunnerState::Draining {
            self.set_status(RunnerState::Draining);
        }
        self.stopping = self.stopping.max(stopping);
        self.stop_held()
    }

    pub(super) fn record_refusals(
        &mut self,
        task: &Task,
        outcome: &TaskOutcome,
    ) -> Result<bool, ProjectError> {
        let tripped = task
            .account
            .and_then(|_| self.refused_row.record(outcome))
            .zip(outcome.run.error.as_ref())
            .filter(|_| self.status != RunnerState::Draining);
        let Some((server, refusal)) = tripped else {
            return Ok(false);
        };
        let text = self.warning(server.stop_text(refusal).into());
        self.scheduler.stopped_on_refusals(task.kind, text)?;
        Ok(true)
    }

    pub(super) fn ending(&mut self) -> Result<Ending, ProjectError> {
        if self.stopping == Stopping::Requested && self.work()? != Work::None {
            return Ok(Ending::StoppedWithWork);
        }
        Ok(Ending::Settled)
    }

    pub(super) fn holds_may_stop(&self) -> bool {
        self.status == RunnerState::Draining
            || self
                .attempts
                .jobs()
                .filter_map(|(job, _)| job.account())
                .any(|id| self.views.get(id).is_some_and(|view| view.hold.paused))
    }

    pub(super) fn stop_held(&mut self) -> Result<(), ProjectError> {
        self.refresh_running()?;
        self.enforce_holds(None);
        Ok(())
    }

    fn refresh_running(&mut self) -> Result<(), ProjectError> {
        for (job, _) in self.attempts.jobs() {
            if let Some(id) = job.account() {
                self.views.refresh(&self.reader, id)?;
            }
        }
        Ok(())
    }

    pub(super) fn enforce_holds(&self, account: Option<AccountId>) {
        let now = OffsetDateTime::now_utc();
        let stopping = self.status == RunnerState::Draining;
        for (job, cancel) in self.attempts.jobs() {
            let owner = job.account();
            if account.is_some_and(|id| owner != Some(id)) {
                continue;
            }
            let drains = match (job, owner.and_then(|id| self.views.get(id))) {
                (Job::Task(task), Some(view)) => {
                    !view.admits(task.kind)
                        || Hold {
                            paused: view.hold.paused || stopping,
                            ..view.hold
                        }
                        .stops(view.state, task.kind, now)
                }
                _ => stopping,
            };
            if drains {
                cancel.drain();
            }
        }
    }

    pub(super) fn publish_account(&mut self, id: AccountId) -> Result<(), ProjectError> {
        if let Some(view) = self.views.refresh(&self.reader, id)? {
            self.hub.publish(|seq| view.event(seq, id));
            self.enforce_holds(Some(id));
        }
        Ok(())
    }

    pub(super) fn drain_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            let _ = self.on_event(event);
        }
    }

    pub(super) fn on_event(&mut self, event: Event) -> Result<(), ProjectError> {
        match event {
            Event::Log { tag, level, text } => self.log(account_of(tag), level, text),
            Event::Phase { tag, ty, phase } => {
                if let Some(id) = account_of(tag) {
                    let phase = PhaseView {
                        ty: TypeKey(ty),
                        phase,
                    };
                    if let Some(view) = self.views.set_phase(&self.reader, id, Some(phase))? {
                        self.hub.publish(|seq| view.event(seq, id));
                    }
                }
            }
            Event::Progress {
                tag,
                ty,
                done,
                total,
                bytes,
            } => {
                let delta = self.attempts.bytes_delta(tag.run, ty, bytes);
                self.totals.bytes = self.totals.bytes.saturating_add(delta);
                if let Some(id) = account_of(tag) {
                    let progress = ProgressView {
                        ty: TypeKey(ty),
                        done,
                        total,
                        bytes,
                    };
                    self.views.set_progress(id, progress);
                    self.hub
                        .publish(|seq| ApiEvent::Progress { seq, id, progress });
                }
            }
            Event::Throttled { tag, host, wait } => {
                self.totals.throttled = self.totals.throttled.saturating_add(1);
                if let Some(account) = account_of(tag) {
                    let alert = Box::new(AlertKind::Throttled {
                        host,
                        wait: wait.as_secs(),
                    });
                    self.hub.publish(|seq| ApiEvent::Alert {
                        seq,
                        account,
                        alert,
                    });
                }
            }
            Event::Prompt { tag, prompt } => self.show_device_code(tag, *prompt),
            Event::PromptDone { tag } => self.device_code_done(tag),
            Event::Counts { .. } | Event::Finished { .. } => {}
        }
        Ok(())
    }
}
