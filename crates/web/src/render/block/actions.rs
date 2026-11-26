/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use maud::{Markup, html};
use vandelay_migrate::flow::api::FinishSteps;
use vandelay_migrate::flow::cli::ActionTarget;
use vandelay_migrate::flow::id::{ActionId, StepId};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::{ActionView, ChoiceView, Confirm};
use vandelay_migrate::jobs::VerifyDepth;

use crate::render::RenderCtx;
use crate::render::confirm::YES;

use super::{Place, STEP_BODY, csrf};

pub const STEP_FIELD: &str = "step";
pub const ACCOUNT_FIELD: &str = "account";
pub const DOMAIN_FIELD: &str = "domain";
pub const CONFIRM_FIELD: &str = "confirm";
pub const CONFIRM_SET_FIELD: &str = "confirm_set";
pub const SURE_FIELD: &str = "sure";
pub const ASK_FIELD: &str = "ask";
pub const DEPTH_FIELD: &str = "depth";
pub const DELIVERED_FIELD: &str = "passwords_delivered";
pub const FINISH_FIELD: &str = "finish";
pub const SCOPE_FIELD: &str = "scope";
pub const ACCOUNTS_FIELD: &str = "accounts";
pub const SCOPE_LISTED: &str = "listed";
const SCOPE_OPEN: &str = "open";
const SCOPE_ALL: &str = "all";
const LISTED_ROWS: u8 = 4;
const HINT: &str = "hint";
const DISABLED: &str = "disabled";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Open,
    All,
}

impl Scope {
    pub fn of(action: ActionId) -> Option<Scope> {
        match (action.target(), action) {
            (ActionTarget::Project | ActionTarget::Domain, _) => None,
            (ActionTarget::Accounts, ActionId::Skip | ActionId::Unskip) => None,
            (ActionTarget::Accounts, action) if action.takes_default_selection() => {
                Some(Scope::Open)
            }
            (ActionTarget::Accounts, _) => Some(Scope::All),
        }
    }

    pub const fn listable(action: ActionId) -> bool {
        matches!(
            action,
            ActionId::Switch | ActionId::Complete | ActionId::AcceptVerify
        )
    }

    pub fn parse(value: &str) -> Option<Scope> {
        hashify::map!(value.as_bytes(), Scope, "open" => Scope::Open, "all" => Scope::All).copied()
    }

    pub const fn name(self) -> &'static str {
        match self {
            Scope::Open => SCOPE_OPEN,
            Scope::All => SCOPE_ALL,
        }
    }

    pub const fn label(self) -> Msg {
        match self {
            Scope::Open => Msg::UiScopeOpen,
            Scope::All => Msg::UiScopeAll,
        }
    }
}

pub fn render(rc: &RenderCtx<'_>, place: Place, actions: &[ActionView]) -> Markup {
    let leading = |view: &ActionView| view.enabled && leads(view.action, place);
    let lead = actions
        .iter()
        .position(|view| view.action != ActionId::Preflight && leading(view))
        .or_else(|| actions.iter().position(leading));
    html! {
        div class="action-row" {
            @for (at, view) in actions.iter().enumerate() {
                (action(rc, place, view, Some(at) == lead))
            }
        }
    }
}

const fn leads(action: ActionId, place: Place) -> bool {
    match action {
        ActionId::Discover => matches!(place, Place::Step(StepId::Accounts | StepId::Account)),
        ActionId::Preflight
        | ActionId::Provision
        | ActionId::Run
        | ActionId::Switch
        | ActionId::ConfirmMx
        | ActionId::Verify
        | ActionId::AcceptVerify
        | ActionId::Complete
        | ActionId::Finish => true,
        _ => false,
    }
}

fn action(rc: &RenderCtx<'_>, place: Place, view: &ActionView, lead: bool) -> Markup {
    let name = view.action.name();
    let class = match (view.confirm, lead) {
        (Confirm::Required, _) => "pill danger",
        (Confirm::None | Confirm::Ask, true) => "pill primary",
        (Confirm::None | Confirm::Ask, false) => "pill secondary",
    };
    let disabled = !view.enabled;
    let hint = view.disabled_hint();
    let hint_id = hint.map(|_| input_id(view.action, HINT, DISABLED));
    let url = rc.url(format_args!("a/{name}"));
    let target = view.action.target();
    let account = place.account().filter(|_| target == ActionTarget::Accounts);
    let listing = account.is_none() && Scope::listable(view.action);
    let scope = match account {
        Some(_) => None,
        None => Scope::of(view.action).filter(|_| !listing),
    };
    let grouped = listing || view.choice != ChoiceView::None;
    html! {
        form class=(if grouped { "action-form grouped" } else { "action-form" }) method="post" action=(url) data-action=(name)
            hx-post=(url) hx-target={ "#" (STEP_BODY) } hx-swap="outerHTML" {
            (csrf(rc))
            @if grouped {
                h2 class="action-title" { (rc.text(view.action.label())) }
            }
            input type="hidden" name=(STEP_FIELD) value=(place.step().name());
            @if let Some(account) = account {
                input type="hidden" name=(ACCOUNT_FIELD) value=(account);
            }
            @if let Some(scope) = scope {
                input type="hidden" name=(SCOPE_FIELD) value=(scope.name());
            }
            @if view.confirm == Confirm::Ask {
                input type="hidden" name=(ASK_FIELD) value=(YES);
            }
            @if target == ActionTarget::Domain {
                @let id = input_id(view.action, DOMAIN_FIELD, "name");
                div class="field-row" {
                    label for=(id) { (rc.text(Msg::ColDomain)) }
                    input type="text" id=(id) name=(DOMAIN_FIELD) spellcheck="false" autocomplete="off" required disabled[disabled];
                }
            }
            @if listing {
                (listed(rc, view.action, disabled))
            }
            (choice(rc, view.action, &view.choice, disabled))
            button class=(class) type="submit" disabled[disabled] aria-describedby=[hint_id.as_deref()] {
                (rc.text(view.action.label()))
            }
            @if let (Some(hint), Some(id)) = (hint, hint_id.as_deref()) {
                p id=(id) class="help" { (rc.text(hint)) }
            }
        }
    }
}

fn listed(rc: &RenderCtx<'_>, action: ActionId, disabled: bool) -> Markup {
    let id = input_id(action, ACCOUNTS_FIELD, SCOPE_LISTED);
    html! {
        fieldset class="choice" disabled[disabled] {
            legend class="visually-hidden" { (rc.text(action.label())) }
            (radio(rc, action, SCOPE_FIELD, SCOPE_ALL, Msg::UiScopeAll, true))
            (radio(rc, action, SCOPE_FIELD, SCOPE_LISTED, Msg::UiScopeListed, false))
            div class="field-row" {
                label for=(id) { (rc.text(Msg::UiListedAccounts)) }
                textarea id=(id) class="mono" name=(ACCOUNTS_FIELD) rows=(LISTED_ROWS) spellcheck="false" autocomplete="off" {}
            }
        }
    }
}

fn choice(rc: &RenderCtx<'_>, action: ActionId, choice: &ChoiceView, disabled: bool) -> Markup {
    let legend = rc.text(action.label());
    match *choice {
        ChoiceView::None => html! {},
        ChoiceView::Depth { default } => html! {
            fieldset class="choice" disabled[disabled] {
                legend class="visually-hidden" { (legend) }
                @for depth in VerifyDepth::ALL {
                    (radio(rc, action, DEPTH_FIELD, depth.as_str(), depth.label(), *depth == default))
                }
            }
        },
        ChoiceView::PasswordsDelivered { required } => {
            let id = input_id(action, DELIVERED_FIELD, "true");
            html! {
                div class="check-line" {
                    input type="checkbox" id=(id) name=(DELIVERED_FIELD) value="true" required[required] disabled[disabled];
                    label for=(id) { (rc.text(Msg::PasswordsDeliveredConfirm)) }
                }
            }
        }
        ChoiceView::Finish { default, eligible } => {
            finish(rc, action, legend, default, eligible, disabled)
        }
    }
}

fn finish(
    rc: &RenderCtx<'_>,
    action: ActionId,
    legend: &str,
    default: FinishSteps,
    eligible: FinishSteps,
    disabled: bool,
) -> Markup {
    html! {
        fieldset class="choice" disabled[disabled] {
            legend class="visually-hidden" { (legend) }
            @for step in eligible.iter() {
                @let id = input_id(action, FINISH_FIELD, step.name());
                div class="check-line" {
                    input type="checkbox" id=(id) name=(FINISH_FIELD) value=(step.name()) checked[default.contains(step)];
                    label for=(id) { (rc.text(step.label())) }
                }
            }
        }
    }
}

fn radio(
    rc: &RenderCtx<'_>,
    action: ActionId,
    field: &str,
    value: &str,
    label: Msg,
    checked: bool,
) -> Markup {
    let id = input_id(action, field, value);
    html! {
        div class="check-line" {
            input type="radio" id=(id) name=(field) value=(value) checked[checked];
            label for=(id) { (rc.text(label)) }
        }
    }
}

fn input_id(action: ActionId, field: &str, value: &str) -> String {
    let name = action.name();
    let mut id = String::with_capacity(2 + name.len() + field.len() + value.len() + 2);
    let _ = write!(id, "a-{name}-{field}-{value}");
    id
}
