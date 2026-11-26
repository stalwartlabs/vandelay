/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crossbeam_channel::Sender;

use crate::flow::api::{Actor, ApiError, ApiErrorKind, Response};
use crate::flow::id::{StepId, TestId};
use crate::flow::msg::{Arg, Msg};
use crate::flow::view::{Block, CheckRow, StepView};
use crate::plan::PlanFingerprint;
use crate::preflight::{self, Tested, report::Check};
use crate::project::ProjectError;

use super::super::attempt::Job;
use super::super::command::Command;
use super::{Dispatcher, NOT_RUNNING};

const PANICKED: &str = "the test stopped unexpectedly";

#[derive(Debug)]
struct Kept {
    what: TestId,
    fingerprint: PlanFingerprint,
    rows: Vec<CheckRow>,
}

#[derive(Debug)]
struct Pending {
    run: u32,
    actor: Actor,
    fingerprint: PlanFingerprint,
    reply: Sender<Response>,
}

#[derive(Debug, Default)]
pub(super) struct Tests {
    kept: Vec<Kept>,
    pending: Option<Pending>,
}

impl Tests {
    pub(super) fn clear(&mut self) {
        self.kept.clear();
    }

    fn forget(&mut self, what: TestId) {
        self.kept.retain(|kept| kept.what != what);
    }

    fn keep(&mut self, what: TestId, fingerprint: PlanFingerprint, rows: Vec<CheckRow>) {
        self.forget(what);
        self.kept.push(Kept {
            what,
            fingerprint,
            rows,
        });
    }

    fn rows(&self, step: StepId, fingerprint: PlanFingerprint) -> Option<&[CheckRow]> {
        let what = step.test()?;
        self.kept
            .iter()
            .find(|kept| kept.what == what && kept.fingerprint == fingerprint)
            .map(|kept| kept.rows.as_slice())
    }
}

impl Dispatcher {
    pub(super) fn test(&mut self, actor: Actor, what: TestId, reply: Sender<Response>) {
        if let Some(refused) = self.test_refused(what) {
            let _ = reply.send(refused);
            return;
        }
        let cancel = self.cancel.child();
        let tag = match self.attempts.begin(Job::Test(what), cancel.clone()) {
            Ok(tag) => tag,
            Err(error) => {
                let _ = reply.send(Response::project_error(&error));
                return;
            }
        };
        let ctx = self.ctx(tag, cancel, None);
        let run = tag.run;
        self.tests.pending = Some(Pending {
            run,
            actor,
            fingerprint: self.plan.fingerprint,
            reply,
        });
        self.spawn_job(
            run,
            move || {
                let result = preflight::test(&ctx, what);
                let error = match &result {
                    Ok(Tested { failed, .. }) => failed.as_ref(),
                    Err(error) => Some(error),
                };
                ctx.settle_secrets(error);
                Command::TestDone {
                    run,
                    result: result
                        .map(|tested| tested.checks)
                        .map_err(|error| Box::new(ApiError::from(&error))),
                }
            },
            Command::test_panicked,
        );
        self.count_running();
    }

    fn test_refused(&self, what: TestId) -> Option<Response> {
        if let Err(error) = self.plan.draft.reachable(what.step()) {
            return Some(Response::from(error));
        }
        if !self.status.dequeues() {
            return Some(Response::refused(&NOT_RUNNING));
        }
        match self.finished() {
            Ok(false) => {}
            Ok(true) => return Some(Response::from(ApiError::from(&ProjectError::Finished))),
            Err(error) => return Some(Response::project_error(&error)),
        }
        if self.tests.pending.is_some() || self.attempts.has_preflight() {
            return Some(Response::error(ApiErrorKind::Busy, Msg::ErrorBusy, None));
        }
        None
    }

    pub(super) fn test_done(&mut self, run: u32, result: Result<Vec<Check>, Box<ApiError>>) {
        self.drain_events();
        self.end_asks(run);
        let job = self.attempts.end(run);
        self.count_running();
        let Some(pending) = self.tests.pending.take_if(|pending| pending.run == run) else {
            return;
        };
        let response = match (job, result) {
            (Some(Job::Test(what)), Ok(checks)) => {
                let rows = checks.into_iter().map(CheckRow::from).collect();
                if pending.fingerprint == self.plan.fingerprint {
                    self.tests.keep(what, pending.fingerprint, rows);
                    self.step(&pending.actor, what.step())
                } else {
                    self.step(&pending.actor, what.step()).with_checks(rows)
                }
            }
            (job, Err(error)) => {
                if let Some(Job::Test(what)) = job {
                    self.tests.forget(what);
                }
                Response::Error(error)
            }
            (_, Ok(_)) => Response::test_error(),
        };
        let _ = pending.reply.send(response);
    }

    pub(super) fn tested(&self, mut view: StepView) -> Response {
        if let Some(rows) = self.tests.rows(view.step, self.plan.fingerprint) {
            view.blocks.push(Block::Checks {
                rows: rows.to_vec(),
            });
        }
        Response::Step(Box::new(view))
    }
}

impl Response {
    fn with_checks(self, rows: Vec<CheckRow>) -> Response {
        match self {
            Response::Step(mut view) => {
                view.blocks.push(Block::Checks { rows });
                Response::Step(view)
            }
            other => other,
        }
    }

    #[cold]
    fn test_error() -> Response {
        Response::error(ApiErrorKind::Internal, Msg::ErrorEngine, Some(&PANICKED))
    }
}

impl Command {
    fn test_panicked(run: u32) -> Command {
        Command::TestDone {
            run,
            result: Err(Box::new(ApiError::new(
                ApiErrorKind::Internal,
                Msg::ErrorEngine,
                Box::new([Arg::Text(PANICKED.into())]),
            ))),
        }
    }
}
