/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, Transaction};
use time::OffsetDateTime;

use crate::flow::api::{AccountRef, Actor, ApiError, ApiErrorKind, Response};
use crate::flow::detect::Found;
use crate::flow::fields::StepDraft;
use crate::flow::id::StepId;
use crate::flow::msg::Msg;
use crate::flow::ops::{OpsCtx, Tick};
use crate::flow::serve::{Carried, Edited, Pending, Stage, ViewCtx};
use crate::flow::session::Unsaved;
use crate::flow::value::FieldEdit;
use crate::flow::view::{Issue, Level, StepView};
use crate::plan::PlanFingerprint;
use crate::project::ProjectError;
use crate::scheduler::{Discovery, Initiator};

use super::Dispatcher;

#[derive(Debug)]
struct Typed {
    actor: Actor,
    basis: PlanFingerprint,
    pending: Vec<Pending>,
}

#[derive(Debug, Default)]
pub(super) struct Forms {
    typed: Vec<Typed>,
    shown: Vec<(Actor, PlanFingerprint)>,
}

impl Forms {
    fn tick(&self, actor: &Actor, plan: PlanFingerprint) -> Tick {
        let seen = self
            .shown
            .iter()
            .any(|(seen, basis)| seen == actor && *basis == plan);
        match seen {
            true => Tick::Shown,
            false => Tick::Plain,
        }
    }

    fn drew(&mut self, actor: &Actor, plan: PlanFingerprint, tick: Tick) {
        self.shown.retain(|(seen, _)| seen != actor);
        if tick == Tick::Shown {
            self.shown.push((actor.clone(), plan));
        }
    }

    fn of(&self, actor: &Actor, plan: PlanFingerprint) -> &[Pending] {
        self.typed
            .iter()
            .find(|typed| typed.actor == *actor && typed.basis == plan)
            .map_or(&[], |typed| typed.pending.as_slice())
    }

    fn set(
        &mut self,
        actor: &Actor,
        step: StepId,
        pending: Option<Pending>,
        plan: PlanFingerprint,
    ) {
        let at = self.typed.iter().position(|typed| typed.actor == *actor);
        match (at, pending) {
            (Some(at), pending) => {
                let Some(typed) = self.typed.get_mut(at) else {
                    return;
                };
                if typed.basis != plan {
                    typed.basis = plan;
                    typed.pending.clear();
                }
                typed.pending.retain(|kept| kept.step != step);
                typed.pending.extend(pending);
                if typed.pending.is_empty() {
                    self.typed.swap_remove(at);
                }
            }
            (None, Some(pending)) => self.typed.push(Typed {
                actor: actor.clone(),
                basis: plan,
                pending: vec![pending],
            }),
            (None, None) => {}
        }
    }

    fn adopt(&mut self, actor: &Actor, Unsaved { basis, pending }: Unsaved, plan: PlanFingerprint) {
        if basis != plan || self.typed.iter().any(|typed| typed.actor == *actor) {
            return;
        }
        self.typed.push(Typed {
            actor: actor.clone(),
            basis,
            pending,
        });
    }

    fn saved(&mut self, actor: &Actor, before: PlanFingerprint, after: PlanFingerprint) {
        self.typed.retain_mut(|typed| {
            if typed.actor == *actor && typed.basis == before {
                typed.basis = after;
            }
            typed.basis == after
        });
    }
}

impl Response {
    fn no_fields(step: StepId) -> Response {
        Response::usage(&format_args!("the {step} step has no fields to edit"))
    }
}

impl Dispatcher {
    fn snapshot(&self) -> Result<Transaction<'_>, ProjectError> {
        Ok(self.reader.unchecked_transaction()?)
    }

    fn ops<'a>(&'a self, conn: &'a Connection) -> OpsCtx<'a> {
        OpsCtx {
            dir: &self.dir,
            plan: &self.plan.draft,
            fingerprint: self.plan.fingerprint,
            conn,
            now: OffsetDateTime::now_utc(),
            live: Some(&self.views),
            preflight_live: self.attempts.has_preflight(),
        }
    }

    pub(super) fn adopt_unsaved(&mut self, actor: &Actor, unsaved: Unsaved) {
        self.forms.adopt(actor, unsaved, self.plan.fingerprint);
    }

    pub(super) fn step(&mut self, actor: &Actor, step: StepId) -> Response {
        if step == StepId::AccountDetail {
            return Response::from(ApiError::new(
                ApiErrorKind::Usage,
                Msg::ErrorAccountDetailNeedsAccount,
                Box::default(),
            ));
        }
        let plan = &self.plan.draft;
        if let Err(error) = plan.reachable(step) {
            return Response::from(error);
        }
        match self
            .snapshot()
            .and_then(|snapshot| self.ops(&snapshot).step(step))
        {
            Ok(Some(view)) => return self.tested(view),
            Ok(None) => {}
            Err(error) => return Response::project_error(&error),
        }
        let detected = match Found::load(&self.reader) {
            Ok(detected) => detected,
            Err(error) => return Response::project_error(&error),
        };
        let ctx = ViewCtx::new(
            Stage::Project,
            self.forms.of(actor, self.plan.fingerprint),
            &detected,
        );
        let Some(mut view) = StepView::form(plan, step, ctx) else {
            return Response::no_fields(step);
        };
        match view.add_discovery(&self.reader, plan, OffsetDateTime::now_utc()) {
            Ok(tick) => {
                if let Some(tick) = tick {
                    self.forms.drew(actor, self.plan.fingerprint, tick);
                }
                self.tested(view)
            }
            Err(error) => Response::project_error(&error),
        }
    }

    pub(super) fn account(&self, account: &AccountRef) -> Response {
        let snapshot = match self.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => return Response::project_error(&error),
        };
        match self.ops(&snapshot).account(account) {
            Ok(view) => Response::Step(Box::new(view)),
            Err(error) => Response::from(ApiError::from(&error)),
        }
    }

    pub(super) fn account_log(&self, account: &AccountRef, after: u64) -> Response {
        let snapshot = match self.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => return Response::project_error(&error),
        };
        match self.ops(&snapshot).log(account, after) {
            Ok((lines, next)) => Response::Log { lines, next },
            Err(error) => Response::from(ApiError::from(&error)),
        }
    }

    pub(super) fn edit(
        &mut self,
        actor: Actor,
        step: StepId,
        mut edits: Vec<FieldEdit>,
    ) -> Response {
        if let Err(error) = self.plan.draft.reachable(step) {
            return Response::from(error);
        }
        if StepDraft::empty(step).is_none() {
            return Response::no_fields(step);
        }
        if let Some(refused) = self.plan_edit_refused() {
            return refused;
        }
        if let Err(error) = self.plan.draft.keep_source_system(&self.reader, &edits) {
            return Response::from(error);
        }
        let detected = match Found::load(&self.reader) {
            Ok(detected) => detected,
            Err(error) => return Response::project_error(&error),
        };
        let discovery = match Discovery::read_for(&self.reader, step, OffsetDateTime::now_utc()) {
            Ok(discovery) => discovery,
            Err(error) => return Response::project_error(&error),
        };
        let seen = self.forms.tick(&actor, self.plan.fingerprint);
        let untick =
            match self
                .plan
                .draft
                .untick(&self.reader, discovery.as_ref(), seen, &mut edits)
            {
                Ok(untick) => untick,
                Err(error) => return Response::project_error(&error),
            };
        let mut draft = self.plan.draft.clone();
        let before = self.plan.fingerprint;
        let ctx = ViewCtx::new(Stage::Project, self.forms.of(&actor, before), &detected);
        let Edited {
            mut view,
            pending,
            carried,
            touched: mut forgotten,
            detected: filled,
            unconfirmed,
        } = match draft.edit(step, edits, ctx) {
            Ok(edited) => edited,
            Err(error) => return Response::from(error),
        };
        let accepted = pending.is_none();
        self.forms.set(&actor, step, pending, before);
        if let Some(Carried { step, pending }) = carried {
            self.forms.set(&actor, step, pending, before);
        }
        if !unconfirmed.is_empty()
            && let Err(error) = self.state.write(move |tx| Found::forget(tx, unconfirmed))
        {
            return Response::project_error(&error);
        }
        if accepted {
            forgotten.extend(filled);
            let saved = if draft == self.plan.draft {
                self.state
                    .write(move |tx| Found::forget(tx, forgotten))
                    .map(|()| Box::default())
            } else {
                self.stage_plan(draft).and_then(|(staged, plan)| {
                    self.apply_plan(plan, move |tx| {
                        Found::forget(tx, forgotten)?;
                        staged.install()
                    })
                })
            };
            match saved {
                Ok(warnings) => view
                    .issues
                    .extend(warnings.into_vec().into_iter().map(Issue::apply_warning)),
                Err(error) => return Response::project_error(&error),
            }
            self.forms.saved(&actor, before, self.plan.fingerprint);
            if untick
                .and_then(|untick| untick.clears(&self.plan.draft))
                .is_some()
                && let Response::Error(error) = self.deselect(Initiator::Operator(actor.clone()))
            {
                view.issues.push(Issue {
                    field: None,
                    level: Level::Warn,
                    msg: error.msg,
                    args: error.args,
                });
            }
        }
        match view.add_discovery(&self.reader, &self.plan.draft, OffsetDateTime::now_utc()) {
            Ok(tick) => {
                if let Some(tick) = tick {
                    self.forms.drew(&actor, self.plan.fingerprint, tick);
                }
                self.tested(view)
            }
            Err(error) => Response::project_error(&error),
        }
    }
}
