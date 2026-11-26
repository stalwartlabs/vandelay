/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::iter;

use axum::response::Html;
use maud::{Markup, html};
use vandelay_migrate::flow::api::ApiError;
use vandelay_migrate::flow::id::{StepId, TestId};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::view::{Block, Issue, Nav, StepView};
use vandelay_migrate::plan::Scope;
use vandelay_migrate::project::runner_file::RunnerKind;
use vandelay_migrate::secrets::VaultFile;

use crate::projects::Hold;

use super::block::{self, Place, RELOAD_SYNC, STEP_BODY, csrf, notice};
use super::icon::Icon;
use super::layout::LIVE;
use super::prompt::STOPPED_EVENT;
use super::table::OUTER_AT_ONCE;
use super::{Ctx, RenderCtx, layout, log, preview};

const DETECT_INPUT: &str = "detect-input";
const DETECT_SUBMIT: &str = "detect-submit";
const DETECT_REASON: &str = "detect-reason";
const TEST_SUBMIT: &str = "test-submit";
const TEST_SYNC: &str = "this:drop";
const PLAN_INPUT: &str = "plan-input";
const PLAN_DISCARD_HELP: &str = "plan-discard-help";
const UNLOCK_TITLE: &str = "unlock-title";
const RUNNER_TITLE: &str = "runner-title";
const UNLOCK_PASSPHRASE: &str = "unlock-passphrase";
const UNLOCK_REPEAT: &str = "unlock-repeat";
const UNLOCK_ISSUES: &str = "unlock-issues";
const PAGE_HEAD: &str = "page-head";
const STEP_RELOAD: &str = "sse:job, sse:resync, sse:stopped";
const FOLLOWED_RELOAD: &str = "sse:job, sse:resync, sse:changed, sse:stopped";

pub fn page(
    ctx: &Ctx<'_>,
    project: &str,
    view: &StepView,
    scope: Scope,
    hold: Hold,
    unlockable: Option<VaultFile>,
) -> Html<String> {
    let followed;
    let ctx = match hold.runs() {
        true => {
            followed = ctx.following(project);
            &followed
        }
        false => ctx,
    };
    let title = ctx.text(view.title);
    let rc = RenderCtx::of_ctx(ctx, project).focused(view.first_invalid());
    let place = Place::of(view);
    let main = html! {
        div id=(PAGE_HEAD) class="page-head" {
            div class="page-title" {
                span class="page-icon" { (Icon::of_step(place.step())) }
                h1 { (title) }
            }
            div class="page-tools" {
                (runner(&rc, hold))
                @match place {
                    Place::Step(step) => {
                        @if let Some(vault) = unlockable {
                            (unlock(&rc, view, step, vault))
                        }
                        (plan(&rc, step, hold))
                    }
                    Place::Account(_) => {
                        a class="pill secondary" href=(Place::Step(StepId::Dashboard).path(project)) {
                            (Icon::ChevronLeft) (rc.text(Msg::UiBack))
                        }
                    }
                }
            }
        }
        @if hold == Hold::Held {
            p class="notice warn" {
                (Icon::TriangleAlert)
                span { (rc.text(Msg::UiProjectInUse)) }
            }
        }
        @if let Place::Step(step) = place {
            @if !StepId::OPS.contains(&step) {
                (trail(&rc, step, scope))
            }
        }
        (body(&rc, view, hold))
        div hidden data-reload=(STEP_BODY) hx-get=(place.path(project))
            hx-trigger=(reload_trigger(place))
            hx-select={ "#" (STEP_BODY) } hx-target={ "#" (STEP_BODY) } hx-swap=(OUTER_AT_ONCE)
            hx-sync=(RELOAD_SYNC) {}
        @if hold.runs() {
            div hidden hx-get=(place.path(project)) hx-trigger={ "sse:" (STOPPED_EVENT) }
                hx-select={ "#" (PAGE_HEAD) } hx-target={ "#" (PAGE_HEAD) } hx-swap="outerHTML" {}
        }
        @if let Place::Account(account) = place {
            (log::lazy(&rc, account))
            (preview::links(&rc, account))
        }
    };
    layout::page(ctx, title, main)
}

fn reload_trigger(place: Place) -> &'static str {
    let follows = match place {
        Place::Step(step) => StepId::OPS.contains(&step),
        Place::Account(_) => true,
    };
    match follows {
        true => FOLLOWED_RELOAD,
        false => STEP_RELOAD,
    }
}

fn runner(rc: &RenderCtx<'_>, hold: Hold) -> Markup {
    let mut runner = String::new();
    match hold {
        Hold::Free | Hold::Held => return html! {},
        Hold::Attached { mode, pid } => {
            let _ = write!(runner, "{} (pid {pid})", mode.name());
        }
        Hold::Embedded => runner.push_str(RunnerKind::Embedded.name()),
    }
    html! {
        details class="tool runner" {
            summary id=(RUNNER_TITLE) class="runner-chip" {
                span class="runner-dot" {}
                span { (rc.msg(Msg::UiRunnerState, &[Arg::Text(runner.into_boxed_str())])) }
                (Icon::ChevronDown)
            }
            section class="tool-panel" aria-labelledby=(RUNNER_TITLE) {
                p class="help" { (rc.text(Msg::UiRunnerHelp)) }
            }
        }
        a class="pill ghost" href=(rc.url(format_args!("prompts"))) { (rc.text(Msg::UiPromptsPending)) }
    }
}

fn unlock(rc: &RenderCtx<'_>, view: &StepView, step: StepId, vault: VaultFile) -> Markup {
    let create = vault == VaultFile::Missing;
    let fields = block::step_form_fields(view);
    let autocomplete = match create {
        true => "new-password",
        false => "current-password",
    };
    html! {
        details class="tool unlock" {
            summary id=(UNLOCK_TITLE) class="pill primary" { (Icon::Lock) (rc.text(Msg::UiUnlockTitle)) (Icon::ChevronDown) }
            section class="tool-panel" aria-labelledby=(UNLOCK_TITLE) {
                p class="help" { (rc.text(Msg::UiUnlockHelp)) " " (rc.text(Msg::UiUnlockKeyFileHelp)) }
                p class="help" {
                    @if create { (rc.text(Msg::UiUnlockCreateHelp)) } @else { (rc.text(Msg::UiUnlockPassphraseHelp)) }
                }
                div id=(UNLOCK_ISSUES) {}
                form class="stack-form" method="post" action=(rc.url(format_args!("unlock"))) data-unlock
                    hx-post=(rc.url(format_args!("unlock"))) hx-target={ "#" (STEP_BODY) } hx-swap="outerHTML"
                    hx-include=[fields] {
                    (csrf(rc))
                    input type="hidden" name="step" value=(step.name());
                    div class="field-row" {
                        label for=(UNLOCK_PASSPHRASE) { (rc.text(Msg::UiPassphrase)) }
                        input type="password" id=(UNLOCK_PASSPHRASE) name="passphrase" autocomplete=(autocomplete) required;
                    }
                    @if create {
                        div class="field-row" {
                            label for=(UNLOCK_REPEAT) { (rc.text(Msg::UiPassphraseRepeat)) }
                            input type="password" id=(UNLOCK_REPEAT) name="repeat" autocomplete="new-password" required;
                        }
                    }
                    button class="pill primary" type="submit" { (rc.text(Msg::UiUnlock)) }
                }
            }
        }
    }
}

pub fn fragment(ctx: &Ctx<'_>, project: &str, view: &StepView, hold: Hold) -> Markup {
    swap(
        &RenderCtx::of_ctx(ctx, project).focused(view.first_invalid()),
        view,
        hold,
    )
}

pub fn swap(rc: &RenderCtx<'_>, view: &StepView, hold: Hold) -> Markup {
    html! {
        (body(rc, view, hold))
        div hx-swap-oob={ "innerHTML:#" (LIVE) } {
            @for found in notices(view).filter(|found| announced(found.msg)) {
                p { (rc.msg(found.msg, &found.args)) }
            }
        }
    }
}

pub fn refused(ctx: &Ctx<'_>, project: &str, refusal: &Issue) -> Markup {
    let rc = RenderCtx::of_ctx(ctx, project);
    html! {
        div hx-swap-oob={ "innerHTML:#" (UNLOCK_ISSUES) } {
            (notice::render(&rc, refusal.level, refusal.msg, &refusal.args))
        }
    }
}

const fn announced(msg: Msg) -> bool {
    matches!(
        msg,
        Msg::UiSaved
            | Msg::UiSavedSelection
            | Msg::UiSystemKept
            | Msg::UiPlanUploaded
            | Msg::IssueApplyWarning
            | Msg::UiActionAccepted
            | Msg::UiAlreadyUnlocked
    )
}

fn notices(view: &StepView) -> impl Iterator<Item = &Issue> {
    view.issues
        .iter()
        .filter(|found| !shown_by_field(view, found))
}

pub fn body(rc: &RenderCtx<'_>, view: &StepView, hold: Hold) -> Markup {
    html! {
        div id=(STEP_BODY) {
            @if StepId::OPS.contains(&view.step) {
                (tabs(rc, view.step))
            }
            div id="step-issues" {
                @for found in notices(view) {
                    (notice::render(rc, found.level, found.msg, &found.args))
                }
            }
            (block::blocks(
                rc,
                view,
                detects(view.step).then(|| detect(rc, view, hold)),
                view.test().map(|what| test(rc, view, what)),
            ))
            (nav(rc, view))
            @if !view.cli.is_empty() {
                section class="tile cli" aria-label=(rc.text(Msg::UiCliCommand)) {
                    details {
                        summary { h2 { (Icon::Terminal) (rc.text(Msg::UiCliCommand)) } (Icon::ChevronDown) }
                        pre class="mono" { code { (view.cli) } }
                    }
                }
            }
            (block::guides(rc, view))
        }
    }
}

fn detect(rc: &RenderCtx<'_>, view: &StepView, hold: Hold) -> Markup {
    let step = view.step;
    let fixed = step == StepId::SourceDetect
        && view.blocks.iter().any(|block| {
            matches!(
                block,
                Block::Notice {
                    msg: Msg::IssueSourceSystemFixed,
                    ..
                }
            )
        });
    let why = if view.finished() {
        Some(Msg::UiDetectFinished)
    } else if fixed {
        Some(Msg::UiDetectSourceFixed)
    } else {
        hold.runs().then_some(Msg::UiDetectUnavailable)
    };
    let off = why.is_some();
    let reason = off.then_some(DETECT_REASON);
    let label = match step {
        StepId::Target => Msg::UiDetectTargetInput,
        _ => Msg::UiDetectInput,
    };
    html! {
        form class="tile inline-form" method="post" action=(rc.url(format_args!("detect")))
            hx-post=(rc.url(format_args!("detect"))) hx-target={ "#" (STEP_BODY) } hx-swap="outerHTML"
            hx-include=[block::step_form_fields(view)] {
            (csrf(rc))
            input type="hidden" name="step" value=(step.name());
            div class="field-row" {
                label for=(DETECT_INPUT) { (rc.text(label)) }
                input type="text" id=(DETECT_INPUT) name="input" spellcheck="false" autocomplete="off" disabled[off] aria-describedby=[reason];
            }
            button id=(DETECT_SUBMIT) class="pill secondary" type="submit" disabled[off] aria-describedby=[reason] { (rc.text(Msg::UiDetect)) }
            @if let (Some(reason), Some(why)) = (reason, why) {
                p id=(reason) class="help" { (rc.text(why)) }
            }
        }
    }
}

fn test(rc: &RenderCtx<'_>, view: &StepView, what: TestId) -> Markup {
    let step = view.step;
    let action = rc.url(format_args!("test/{}", what.name()));
    html! {
        form class="form-actions" method="post" action=(action)
            hx-post=(action) hx-target={ "#" (STEP_BODY) } hx-swap="outerHTML" hx-sync=(TEST_SYNC)
            hx-include=[block::step_form_fields(view)] {
            (csrf(rc))
            input type="hidden" name="step" value=(step.name());
            button id=(TEST_SUBMIT) class="pill secondary" type="submit" { (rc.text(Msg::UiTestConnection)) }
        }
    }
}

fn tabs(rc: &RenderCtx<'_>, open: StepId) -> Markup {
    html! {
        nav class="tabs" aria-label=(rc.text(Msg::UiOpsScreens)) {
            @for step in StepId::OPS {
                @let current = step == open;
                a class="tab"
                    href=(rc.url(format_args!("s/{}", step.name())))
                    aria-current=[current.then_some("page")] {
                    (Icon::of_step(step)) (rc.text(step.title()))
                }
            }
        }
    }
}

fn trail(rc: &RenderCtx<'_>, open: StepId, scope: Scope) -> Markup {
    let steps = iter::successors(Some(StepId::Start), |step| Nav::of(*step, scope).next).skip(1);
    html! {
        nav aria-label=(rc.text(Msg::UiSetupSteps)) {
            ol class="trail" {
                @for step in steps {
                    li {
                        a href=(rc.url(format_args!("s/{}", step.name())))
                            aria-current=[(step == open).then_some("step")] {
                            (rc.text(step.title()))
                        }
                    }
                }
            }
        }
    }
}

fn nav(rc: &RenderCtx<'_>, view: &StepView) -> Markup {
    html! {
        @if view.nav.back.is_some() || view.nav.next.is_some() {
            nav class="form-actions" aria-label=(rc.text(Msg::UiSteps)) {
                @if let Some(back) = view.nav.back {
                    a class="pill secondary" rel="prev" href=(rc.url(format_args!("s/{}", back.name()))) {
                        (Icon::ChevronLeft) (rc.text(Msg::UiBack))
                    }
                }
                @if let Some(next) = view.nav.next {
                    a class="pill primary" rel="next" href=(rc.url(format_args!("s/{}", next.name()))) {
                        (rc.text(Msg::UiNext)) (Icon::ChevronRight)
                    }
                }
            }
        }
    }
}

fn plan(rc: &RenderCtx<'_>, step: StepId, hold: Hold) -> Markup {
    html! {
        details class="tool" {
            summary class="pill secondary" { (Icon::FileCode) (rc.text(Msg::UiPlan)) (Icon::ChevronDown) }
            section class="tool-panel wide" aria-label=(rc.text(Msg::UiPlan)) {
                div class="form-actions" {
                    a class="pill secondary" href=(rc.url(format_args!("plan"))) download="plan.toml" {
                        (Icon::Download) (rc.text(Msg::UiPlanDownload))
                    }
                    @if hold.runs() {
                        form class="inline-form" method="post" action=(rc.url(format_args!("plan/reload"))) {
                            (csrf(rc))
                            input type="hidden" name="step" value=(step.name());
                            button class="pill secondary" type="submit" { (rc.text(Msg::UiPlanReload)) }
                        }
                        details class="confirm" {
                            summary class="pill danger" aria-describedby=(PLAN_DISCARD_HELP) { (rc.text(Msg::UiPlanDiscard)) }
                            form class="inline-form" method="post" action=(rc.url(format_args!("plan/discard"))) {
                                (csrf(rc))
                                input type="hidden" name="step" value=(step.name());
                                button class="pill danger" type="submit" { (rc.text(Msg::UiConfirm)) }
                            }
                        }
                    }
                }
                @if hold.runs() {
                    p id=(PLAN_DISCARD_HELP) class="help" { (rc.text(Msg::UiPlanDiscardHelp)) }
                }
                @if hold != Hold::Held {
                    form class="stack-form" method="post" action=(rc.url(format_args!("plan/upload")))
                        hx-post=(rc.url(format_args!("plan/upload"))) hx-target={ "#" (STEP_BODY) } hx-swap="outerHTML" {
                        (csrf(rc))
                        input type="hidden" name="step" value=(step.name());
                        div class="field-row" {
                            label for=(PLAN_INPUT) { (rc.text(Msg::UiPlanUpload)) }
                            textarea id=(PLAN_INPUT) class="mono" name="plan" rows="8" spellcheck="false" autocomplete="off" required {}
                        }
                        button class="pill secondary" type="submit" { (rc.text(Msg::UiPlanUpload)) }
                    }
                }
            }
        }
    }
}

const fn detects(step: StepId) -> bool {
    matches!(step, StepId::Target | StepId::SourceDetect)
}

fn shown_by_field(view: &StepView, found: &Issue) -> bool {
    let Some(field) = found.field else {
        return false;
    };
    view.blocks.iter().any(|block| match block {
        Block::Fields { fields, .. } => fields
            .iter()
            .any(|shown| shown.id == field && shown.issue.as_ref() == Some(found)),
        _ => false,
    })
}

pub fn error(ctx: &Ctx<'_>, error: &ApiError) -> Html<String> {
    let text = ctx.msg(error.msg, &error.args);
    let main = html! {
        h1 { (ctx.text(Msg::UiProjects)) }
        p class="notice error" role="alert" {
            (Icon::CircleAlert)
            span { (text) }
        }
        p { a href="/" { (ctx.text(Msg::UiBack)) } }
    };
    layout::page(ctx, ctx.text(Msg::UiProjects), main)
}

pub fn not_found(ctx: &Ctx<'_>) -> Html<String> {
    let title = ctx.text(Msg::UiNotFound);
    let main = html! {
        h1 { (title) }
        p { a href="/" { (ctx.text(Msg::UiBack)) } }
    };
    layout::page(ctx, title, main)
}
