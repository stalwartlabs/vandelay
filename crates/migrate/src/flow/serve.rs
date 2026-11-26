/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::slice;

use crate::plan::{Plan, PlanIssue, PlanIssues, Scope, SecretRef};

use super::api::ApiError;
use super::detect::Found;
use super::edit::Rejected;
use super::error::{FieldError, FlowError};
use super::fields::{FieldId, StepDraft};
use super::id::StepId;
use super::msg::{Arg, Args, Msg};
use super::steps::SYSTEMS;
use super::value::{FieldEdit, Kind, Origin, Value};
use super::view::{Block, FieldView, Issue, Level, Nav, StepView};

const ASK: Value = Value::Secret(SecretRef::Ask);

const SERVER_STEPS: [StepId; 9] = [
    StepId::Start,
    StepId::Target,
    StepId::SourceDetect,
    StepId::SourceAccess,
    StepId::Accounts,
    StepId::Data,
    StepId::Provisioning,
    StepId::Cutover,
    StepId::Preflight,
];

const ACCOUNT_STEPS: [StepId; 9] = [
    StepId::Start,
    StepId::Target,
    StepId::SourceDetect,
    StepId::SourceAccess,
    StepId::Account,
    StepId::Data,
    StepId::Provisioning,
    StepId::Cutover,
    StepId::Preflight,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Draft,
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub step: StepId,
    pub edits: Vec<FieldEdit>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, Copy)]
pub struct ViewCtx<'a> {
    pub stage: Stage,
    pub pending: &'a [Pending],
    pub detected: &'a [Found],
}

impl<'a> ViewCtx<'a> {
    pub fn new(stage: Stage, pending: &'a [Pending], detected: &'a [Found]) -> ViewCtx<'a> {
        ViewCtx {
            stage,
            pending,
            detected,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    pub step: StepId,
    pub pending: Option<Pending>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edited {
    pub view: StepView,
    pub pending: Option<Pending>,
    pub carried: Option<Carried>,
    pub touched: Vec<FieldId>,
    pub detected: Vec<FieldId>,
    pub unconfirmed: Vec<FieldId>,
}

struct Form<'a> {
    draft: StepDraft,
    pending: Option<&'a Pending>,
    filled: Vec<&'a Found>,
    defaults: StepDraft,
}

impl<'a> Form<'a> {
    fn of(
        plan: &Plan,
        step: StepId,
        pending: &'a [Pending],
        detected: &'a [Found],
    ) -> Option<Form<'a>> {
        let mut draft = StepDraft::from_plan(step, plan)?;
        let pending = pending.iter().find(|pending| pending.step == step);
        let edits = pending.map_or(&[][..], |pending| pending.edits.as_slice());
        for edit in edits {
            if let Ok(value) = edit.field.spec().kind.accept(edit.value.clone()) {
                draft.set(edit.field, &value).ok();
            }
        }
        let mut filled = Vec::new();
        if draft.agrees_with(detected) {
            for found in detected {
                if edits.iter().all(|edit| edit.field != found.field) && draft.fill_detected(found)
                {
                    filled.push(found);
                }
            }
        }
        let defaults = draft.defaults()?;
        Some(Form {
            draft,
            pending,
            filled,
            defaults,
        })
    }

    fn field(&self, id: FieldId, issues: &[Issue], enabled: bool) -> FieldView {
        let value = match self.draft.get(id) {
            Value::Absent if matches!(id.spec().kind, Kind::Bool) => self.defaults.get(id),
            value => value,
        };
        let origin = match self.filled.iter().find(|found| found.field == id) {
            Some(found) => found.origin(),
            None if value == Value::Absent || self.defaults.get(id) == value => Origin::Default,
            None => Origin::Operator,
        };
        FieldView {
            id,
            value,
            origin,
            issue: issues.iter().find(|issue| issue.field == Some(id)).cloned(),
            enabled,
        }
    }
}

impl Pending {
    fn carry(plan: &Plan, ctx: ViewCtx<'_>, edit: FieldEdit) -> Option<Carried> {
        let step = edit.field.spec().step;
        let field = edit.field;
        let mut pending = ctx
            .pending
            .iter()
            .find(|kept| kept.step == step)
            .cloned()
            .unwrap_or_else(|| Pending {
                step,
                edits: Vec::new(),
                issues: Vec::new(),
            });
        let before = pending
            .edits
            .extract_if(.., |known| known.field == field)
            .last();
        let echo = Form::of(plan, step, slice::from_ref(&pending), ctx.detected)
            .is_some_and(|form| form.draft.get(field) == edit.value);
        match (echo, before) {
            (true, None) => return None,
            (true, Some(_)) => pending.issues.clear(),
            (false, before) => {
                if before.as_ref() != Some(&edit) {
                    pending.issues.clear();
                }
                pending.edits.push(edit);
            }
        }
        Some(Carried {
            step,
            pending: (!pending.edits.is_empty()).then_some(pending),
        })
    }
}

impl Scope {
    const fn steps(self) -> &'static [StepId] {
        match self {
            Scope::Server => &SERVER_STEPS,
            Scope::Account => &ACCOUNT_STEPS,
        }
    }

    pub const fn label(self) -> Msg {
        match self {
            Scope::Server => Msg::ScopeServer,
            Scope::Account => Msg::ScopeAccount,
        }
    }
}

impl Nav {
    pub fn of(step: StepId, scope: Scope) -> Nav {
        let mut pairs = scope.steps().windows(2);
        let back = pairs.clone().find_map(|pair| match pair {
            [back, current] if *current == step => Some(*back),
            _ => None,
        });
        let next = pairs.find_map(|pair| match pair {
            [current, next] if *current == step => Some(*next),
            _ => None,
        });
        Nav { back, next }
    }
}

impl FieldId {
    pub fn is_mirrored(self) -> bool {
        StepId::ALL.iter().any(|step| step.mirrored() == Some(self))
    }
}

impl StepId {
    pub const fn mirrored(self) -> Option<FieldId> {
        match self {
            StepId::SourceDetect => Some(FieldId::SourceSystem),
            _ => None,
        }
    }

    pub fn in_scope(self, scope: Scope) -> bool {
        scope.steps().contains(&self)
    }

    pub fn resume(plan: &Plan, progress: Progress) -> StepId {
        if plan.target().is_err() {
            StepId::Target
        } else if plan.source().is_err() {
            StepId::SourceDetect
        } else if plan.cutover_proxy().is_err() {
            StepId::Cutover
        } else {
            match progress {
                Progress::Finished => StepId::Verify,
                Progress::Started => StepId::Dashboard,
                Progress::Discovered => StepId::Preflight,
                Progress::Fresh => match plan.scope {
                    Scope::Server => StepId::Accounts,
                    Scope::Account => StepId::Account,
                },
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Fresh,
    Discovered,
    Started,
    Finished,
}

impl StepView {
    pub fn form(plan: &Plan, step: StepId, ctx: ViewCtx<'_>) -> Option<StepView> {
        let form = Form::of(plan, step, ctx.pending, ctx.detected)?;
        let mut issues = form
            .pending
            .map_or_else(Vec::new, |pending| pending.issues.clone());
        if form.pending.is_none() {
            plan.step_issues(step, &mut issues);
            StepDraft::check(step, plan, &mut issues);
            issues.retain(|issue| {
                issue.level != Level::Warn
                    || issue.msg != Msg::FieldRequired
                    || issue
                        .field
                        .is_none_or(|field| form.draft.get(field) == Value::Absent)
            });
        }
        let mut general = Vec::new();
        let mut advanced = Vec::new();
        for spec in FieldId::of_step(step) {
            if !form.draft.visible(spec.id) {
                continue;
            }
            let enabled = !(spec.id == FieldId::Scope && ctx.stage == Stage::Project);
            let view = form.field(spec.id, &issues, enabled);
            match spec.advanced {
                true => advanced.push(view),
                false => general.push(view),
            }
        }
        let mut blocks = Vec::with_capacity(4);
        let mut chosen = None;
        let mut nav = Nav::of(step, plan.scope);
        if let Some(id) = step.mirrored()
            && let Some(mirror) = Form::of(plan, id.spec().step, ctx.pending, ctx.detected)
        {
            if mirror.draft.get(id) == Value::Absent {
                nav.next = None;
                if issues.iter().all(|issue| issue.field != Some(id)) {
                    issues.push(Issue {
                        level: Level::Warn,
                        ..Issue::from_flow(&FlowError::Field {
                            field: id,
                            error: FieldError::Required,
                        })
                    });
                }
            }
            blocks.push(Block::Fields {
                section: Msg::SectionSourceSystem,
                advanced: false,
                fields: vec![mirror.field(id, &issues, true)],
            });
            chosen = (mirror.draft.get(id) != Value::Absent).then_some(mirror.draft);
        }
        for (fields, advanced, section) in [
            (general, false, Msg::SectionGeneral),
            (advanced, true, Msg::SectionAdvanced),
        ] {
            if !fields.is_empty() {
                blocks.push(Block::Fields {
                    section,
                    advanced,
                    fields,
                });
            }
        }
        if let Some(chosen) = &chosen {
            let saved = plan.source.as_ref().map(|source| source.system().name());
            let (msg, args) = match (saved, chosen.get(FieldId::SourceSystem)) {
                (None, _) => (Msg::NoticeSystemKept, Args::default()),
                (Some(saved), Value::Choice(name)) if *name != *saved => {
                    let label = SYSTEMS
                        .iter()
                        .find(|choice| choice.name == saved)
                        .map_or_else(|| Arg::Text(saved.into()), |choice| Arg::Msg(choice.label));
                    (Msg::NoticeSystemChangeKept, Box::from([label]))
                }
                (Some(_), _) => (Msg::NoticeAccessNext, Args::default()),
            };
            blocks.push(Block::Notice {
                level: Level::Info,
                msg,
                args,
            });
        }
        blocks.extend(
            form.draft
                .guides_beside(chosen.as_ref())
                .map(|guide| Block::Guide { guide }),
        );
        let mut cli = String::new();
        form.draft.write_cli(&mut cli).ok()?;
        Some(StepView {
            step,
            title: step.title(),
            blocks,
            issues,
            nav,
            cli: cli.into_boxed_str(),
        })
    }
}

impl Plan {
    fn step_issues(&self, step: StepId, issues: &mut Vec<Issue>) {
        let mut push = |issue: &PlanIssue, level: Level| {
            let issue = Issue {
                level,
                ..Issue::from_plan(issue)
            };
            if issue.field.is_none_or(|field| field.spec().step == step) {
                issues.push(issue);
            }
        };
        if let Err(PlanIssues(found)) = self.validate() {
            found.iter().for_each(|issue| push(issue, Level::Error));
        }
        let missing = [
            self.target().err(),
            self.source().err(),
            self.cutover_proxy().err(),
        ];
        missing
            .iter()
            .flatten()
            .for_each(|issue| push(issue, Level::Warn));
    }

    pub fn edit(
        &mut self,
        step: StepId,
        mut edits: Vec<FieldEdit>,
        ctx: ViewCtx<'_>,
    ) -> Result<Edited, ApiError> {
        let mirrored = step
            .mirrored()
            .and_then(|field| edits.extract_if(.., |edit| edit.field == field).last())
            .map(|FieldEdit { field, value }| {
                field
                    .spec()
                    .kind
                    .accept(value)
                    .map(|value| FieldEdit { field, value })
                    .map_err(|error| ApiError::from(&FlowError::Field { field, error }))
            })
            .transpose()?;
        if let Some(kept) = ctx.pending.iter().find(|kept| kept.step == step) {
            let mut inherited: Vec<FieldEdit> = kept
                .edits
                .iter()
                .filter(|kept| {
                    (kept.field.is_mirrored() || kept.value == ASK)
                        && edits.iter().all(|edit| edit.field != kept.field)
                })
                .cloned()
                .collect();
            if !inherited.is_empty() {
                inherited.append(&mut edits);
                edits = inherited;
            }
        }
        let detected = ctx.detected;
        let touched: Vec<FieldId> = edits.iter().map(|edit| edit.field).collect();
        let attempted: Vec<FieldEdit> = edits
            .iter()
            .filter_map(|edit| match edit.field.spec().kind {
                Kind::Secret => {
                    let ask = match &edit.value {
                        Value::Text(text) | Value::Choice(text) => {
                            Kind::Secret.parse(text) == Ok(ASK)
                        }
                        value => *value == ASK,
                    };
                    ask.then_some(FieldEdit {
                        field: edit.field,
                        value: ASK,
                    })
                }
                _ => Some(edit.clone()),
            })
            .collect();
        let untouched: Vec<Found> = detected
            .iter()
            .filter(|found| edits.iter().all(|edit| edit.field != found.field))
            .cloned()
            .collect();
        let (pending, applied, unconfirmed) = match StepDraft::apply(self, step, detected, edits) {
            Ok(applied) => (None, applied.detected, Vec::new()),
            Err(Rejected::Issues(issues)) => (
                Some(Pending {
                    step,
                    edits: attempted,
                    issues,
                }),
                Vec::new(),
                Vec::new(),
            ),
            Err(Rejected::Unconfirmed { issues, fields }) => (
                Some(Pending {
                    step,
                    edits: attempted,
                    issues,
                }),
                Vec::new(),
                fields,
            ),
            Err(Rejected::Refused(error)) => return Err(ApiError::from(&error)),
        };
        let carried = mirrored.and_then(|edit| {
            let ctx = ViewCtx {
                detected: &untouched,
                ..ctx
            };
            Pending::carry(self, ctx, edit)
        });
        let mut shown = Vec::with_capacity(2);
        shown.extend(pending);
        match &carried {
            Some(carried) => shown.extend(carried.pending.clone()),
            None => shown.extend(
                step.mirrored()
                    .and_then(|field| {
                        ctx.pending
                            .iter()
                            .find(|kept| kept.step == field.spec().step)
                    })
                    .cloned(),
            ),
        }
        let shown_ctx = ViewCtx {
            stage: ctx.stage,
            pending: &shown,
            detected: &untouched,
        };
        let view = StepView::form(self, step, shown_ctx);
        let pending = shown.into_iter().find(|kept| kept.step == step);
        let mut view = view.ok_or_else(|| ApiError::from(&FlowError::NeedsRunner))?;
        for block in &mut view.blocks {
            let Block::Fields { fields, .. } = block else {
                continue;
            };
            for field in fields {
                if let Some(found) = detected
                    .iter()
                    .find(|found| found.field == field.id && applied.contains(&found.field))
                {
                    field.origin = found.origin();
                }
            }
        }
        Ok(Edited {
            view,
            pending,
            carried,
            touched,
            detected: applied,
            unconfirmed,
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/serve/tests.rs"]
mod tests;
