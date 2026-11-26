/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use vandelay_migrate::flow::api::{
    AccountRef, ActionChoice, ActionOn, Actor, Confirmation, FinishStep, FinishSteps, Request,
    Response as ApiResponse,
};
use vandelay_migrate::flow::cli::ActionTarget;
use vandelay_migrate::flow::id::{ActionId, StepId, TableId};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::table::SelectionRef;
use vandelay_migrate::flow::view::{Block, Datum, Level};
use vandelay_migrate::jobs::{AccountId, VerifyDepth};

use crate::app::App;
use crate::projects::Slot;
use crate::render::RenderCtx;
use crate::render::block::actions::{
    ACCOUNT_FIELD, ACCOUNTS_FIELD, ASK_FIELD, CONFIRM_SET_FIELD, DELIVERED_FIELD, DEPTH_FIELD,
    DOMAIN_FIELD, FINISH_FIELD, SCOPE_FIELD, SCOPE_LISTED, STEP_FIELD, SURE_FIELD, Scope,
};
use crate::render::block::{Place, STEP_TARGET, account_id};
use crate::render::confirm::{Ask, Confirm, YES, sure};
use crate::session::Authed;

use super::projects::not_found;
use super::tables::{Here, confirming, unexpected};
use super::wizard::{Reply, answer, note, refreshed};
use super::{blocking, see_other};

const TRUE: &str = "true";
const LISTED_SEPARATOR: &str = "\n";
const ABOUT_SEPARATOR: &str = ", ";

#[derive(Debug, Default)]
struct Fields<'a> {
    step: Option<&'a str>,
    scope: Option<&'a str>,
    account: Option<&'a str>,
    accounts: Option<&'a str>,
    domain: Option<&'a str>,
    depth: Option<&'a str>,
    delivered: Option<&'a str>,
    confirm: Option<&'a str>,
    confirm_set: Option<&'a str>,
    ask: Option<&'a str>,
    sure: Option<&'a str>,
    finish: FinishSteps,
    malformed: bool,
}

impl<'a> Fields<'a> {
    fn read(pairs: &'a [(String, String)]) -> Fields<'a> {
        let mut fields = Fields::default();
        for (key, value) in pairs {
            let value = value.as_str();
            let malformed = hashify::fnc_map!(key.as_bytes(),
                "step" => fields.step.replace(value).is_some(),
                "scope" => fields.scope.replace(value).is_some(),
                "account" => fields.account.replace(value).is_some(),
                "accounts" => fields.accounts.replace(value).is_some(),
                "domain" => fields.domain.replace(value).is_some(),
                "depth" => fields.depth.replace(value).is_some(),
                "passwords_delivered" => fields.delivered.replace(value).is_some(),
                "confirm" => fields.confirm.replace(value).is_some(),
                "confirm_set" => fields.confirm_set.replace(value).is_some(),
                "ask" => fields.ask.replace(value).is_some(),
                "sure" => fields.sure.replace(value).is_some(),
                "delivery" => true,
                "finish" => match FinishStep::from_name(value.as_bytes()) {
                    Some(step) if !fields.finish.contains(step) => {
                        fields.finish = fields.finish.with(step);
                        false
                    }
                    Some(_) | None => true,
                },
                _ => false
            );
            fields.malformed |= malformed;
        }
        fields
    }

    fn choice(&self, action: ActionId) -> Option<ActionChoice> {
        let finish = (!self.finish.is_empty()).then_some(self.finish);
        match (action, self.depth, self.delivered, finish) {
            (ActionId::Finish, None, None, _) => Some(ActionChoice::Finish { steps: self.finish }),
            (_, None, None, None) => Some(ActionChoice::None),
            (ActionId::Verify, Some(depth), None, None) => {
                VerifyDepth::parse(depth).map(ActionChoice::Depth)
            }
            (ActionId::Switch, None, Some(TRUE), None) => Some(ActionChoice::PasswordsDelivered),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Project,
    Domain(Box<str>),
    Account(AccountId),
    Scope(Scope),
    Listed(Box<[Box<str>]>),
}

impl Target {
    fn parse(action: ActionId, fields: &Fields<'_>) -> Option<Target> {
        let listed = fields.accounts.filter(|text| !text.trim().is_empty());
        match (
            action.target(),
            fields.account,
            fields.scope,
            fields.domain,
            listed,
        ) {
            (ActionTarget::Project, None, None, None, None) => Some(Target::Project),
            (ActionTarget::Domain, None, None, Some(domain), None) => Some(domain.trim())
                .filter(|domain| !domain.is_empty())
                .map(|domain| Target::Domain(domain.into())),
            (ActionTarget::Accounts, Some(account), None, None, None) => {
                account_id(account).map(Target::Account)
            }
            (ActionTarget::Accounts, None, Some(SCOPE_LISTED), None, Some(text))
                if Scope::listable(action) =>
            {
                Some(Target::Listed(
                    text.lines()
                        .map(str::trim)
                        .filter(|address| !address.is_empty())
                        .map(Box::from)
                        .collect(),
                ))
            }
            (ActionTarget::Accounts, None, Some(scope), None, None) => Scope::parse(scope)
                .filter(|scope| Scope::of(action) == Some(*scope))
                .map(Target::Scope),
            _ => None,
        }
    }

    fn on(&self) -> ActionOn {
        match self {
            Target::Project => ActionOn::Project,
            Target::Domain(domain) => ActionOn::Domain(domain.clone()),
            Target::Account(id) => ActionOn::Accounts(SelectionRef::Accounts(Box::new([*id]))),
            Target::Scope(Scope::Open) => {
                ActionOn::Accounts(SelectionRef::Selection(TableId::Accounts))
            }
            Target::Scope(Scope::All) => ActionOn::Accounts(SelectionRef::All),
            Target::Listed(addresses) => {
                ActionOn::Accounts(SelectionRef::Addresses(addresses.clone()))
            }
        }
    }

    fn address(&self, slot: &Slot, actor: &Actor) -> Option<Box<str>> {
        let Target::Account(id) = *self else {
            return None;
        };
        account_address(slot, actor, id)
    }
}

pub(super) fn account_address(slot: &Slot, actor: &Actor, id: AccountId) -> Option<Box<str>> {
    let request = Request::Account {
        id: AccountRef::Id(id),
    };
    let ApiResponse::Step(view) = slot.request(actor, request) else {
        return None;
    };
    view.blocks.into_iter().find_map(|block| match block {
        Block::Summary { rows } => rows
            .into_iter()
            .find_map(|row| match (row.label, row.value) {
                (Msg::ColAddress, Datum::Text(address)) => Some(address),
                _ => None,
            }),
        _ => None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Never,
    Unanswered,
    Answered,
}

impl Asked {
    fn parse(fields: &Fields<'_>) -> Option<Asked> {
        match (fields.ask, fields.sure) {
            (None, _) => Some(Asked::Never),
            (Some(ask), None) if sure(ask) => Some(Asked::Unanswered),
            (Some(ask), Some(answer)) if sure(ask) && sure(answer) => Some(Asked::Answered),
            (Some(_), _) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActionForm {
    action: ActionId,
    target: Target,
    choice: ActionChoice,
    confirm: Option<Confirmation>,
    asked: Asked,
}

impl ActionForm {
    fn parse(action: ActionId, fields: &Fields<'_>) -> Option<ActionForm> {
        if fields.malformed {
            return None;
        }
        Some(ActionForm {
            action,
            target: Target::parse(action, fields)?,
            choice: fields.choice(action)?,
            confirm: fields
                .confirm
                .zip(fields.confirm_set)
                .and_then(|(typed, set)| Confirmation::from_parts(typed.trim(), set)),
            asked: Asked::parse(fields)?,
        })
    }

    fn unanswered(&self) -> bool {
        self.asked == Asked::Unanswered
    }

    fn request(&self) -> Request {
        Request::Action {
            action: self.action,
            on: self.target.on(),
            choice: self.choice,
            confirm: self.confirm,
        }
    }

    fn kept(&self, step: StepId) -> Vec<(&'static str, String)> {
        let mut kept = vec![(STEP_FIELD, step.name().to_owned())];
        match &self.target {
            Target::Project => {}
            Target::Domain(domain) => kept.push((DOMAIN_FIELD, domain.as_ref().to_owned())),
            Target::Account(id) => kept.push((ACCOUNT_FIELD, id.to_string())),
            Target::Scope(scope) => kept.push((SCOPE_FIELD, scope.name().to_owned())),
            Target::Listed(addresses) => {
                kept.push((SCOPE_FIELD, SCOPE_LISTED.to_owned()));
                kept.push((ACCOUNTS_FIELD, addresses.join(LISTED_SEPARATOR)));
            }
        }
        match self.choice {
            ActionChoice::None | ActionChoice::Sample(_) => {}
            ActionChoice::Depth(depth) => kept.push((DEPTH_FIELD, depth.as_str().to_owned())),
            ActionChoice::PasswordsDelivered => kept.push((DELIVERED_FIELD, TRUE.to_owned())),
            ActionChoice::Finish { steps } => {
                kept.extend(
                    steps
                        .iter()
                        .map(|step| (FINISH_FIELD, step.name().to_owned())),
                );
            }
        }
        match self.asked {
            Asked::Never => {}
            Asked::Unanswered => kept.push((ASK_FIELD, YES.to_owned())),
            Asked::Answered => {
                kept.push((ASK_FIELD, YES.to_owned()));
                kept.push((SURE_FIELD, YES.to_owned()));
            }
        }
        kept
    }

    fn about(&self, rc: &RenderCtx<'_>, address: Option<&str>) -> Vec<String> {
        let mut about = Vec::with_capacity(1 + FinishStep::ALL.len());
        match &self.target {
            Target::Project => {}
            Target::Domain(domain) => {
                about.push(format!("{}: {domain}", rc.text(Msg::ColDomain)));
            }
            Target::Account(id) => about.push(match address {
                Some(address) => format!("{}: {address}", rc.text(Msg::ColAddress)),
                None => format!("{}: {id}", rc.text(Msg::StepAccount)),
            }),
            Target::Scope(scope) => about.push(rc.text(scope.label()).to_owned()),
            Target::Listed(addresses) => {
                about.push(format!(
                    "{}: {}",
                    rc.text(Msg::UiScopeListed),
                    addresses.join(ABOUT_SEPARATOR)
                ));
            }
        }
        let chosen = match self.choice {
            ActionChoice::None | ActionChoice::Sample(_) => None,
            ActionChoice::Depth(depth) => Some(depth.label()),
            ActionChoice::PasswordsDelivered => Some(Msg::PasswordsDeliveredConfirm),
            ActionChoice::Finish { steps } => {
                about.extend(steps.iter().map(|step| rc.text(step.label()).to_owned()));
                None
            }
        };
        about.extend(chosen.map(|msg| rc.text(msg).to_owned()));
        about.extend(self.action.no_undo().map(|msg| rc.text(msg).to_owned()));
        about
    }
}

pub async fn act(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, action)): Path<(String, String)>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let fields = Fields::read(&pairs);
    let (Some(action), Some(slot), Some(place)) = (
        ActionId::from_name(action.as_bytes()),
        app.projects.get(&id),
        fields
            .step
            .and_then(|step| Place::parse(step, fields.account)),
    ) else {
        return not_found(&app, &headers);
    };
    let Some(form) = ActionForm::parse(action, &fields) else {
        let refused = ApiResponse::Error(Box::new(unexpected()));
        return answer(&app, &authed, &headers, &slot, place, Ok(refused)).await;
    };
    let reply = Reply::of(&headers);
    if form.unanswered() {
        let here = Here {
            app: &app,
            authed: &authed,
            headers: &headers,
            reply,
        };
        let rc = RenderCtx::new(&authed.csrf, &slot.id);
        let url = rc.url(format_args!("a/{}", action.name()));
        let back = place.path(&slot.id);
        let about = form.about(&rc, None);
        let kept = form.kept(place.step());
        let asked = Confirm {
            url: &url,
            target: STEP_TARGET,
            title: rc.text(Msg::ConfirmAutoSwitch),
            ask: Ask::Yes,
            about: &about,
            fields: &kept,
            back: &back,
        };
        return confirming(here, &rc, &back, &asked);
    }
    let worker = slot.clone();
    let requester = authed.actor();
    let answered = blocking(move || {
        let response = {
            let _writing = worker.writing();
            worker.request(&requester, form.request())
        };
        let address = match &response {
            ApiResponse::Error(error) if error.confirmation().is_some() => {
                form.target.address(&worker, &requester)
            }
            _ => None,
        };
        (form, response, address)
    })
    .await;
    let (form, response, address) = match answered {
        Ok(answered) => answered,
        Err(aborted) => return aborted.into_response(),
    };
    match response {
        ApiResponse::Accepted { .. } => {
            accepted(&app, &authed, &headers, &slot, place, action, reply).await
        }
        ApiResponse::Done { warnings } if warnings.is_empty() => {
            accepted(&app, &authed, &headers, &slot, place, action, reply).await
        }
        ApiResponse::Error(error) if let Some(confirmation) = error.confirmation() => {
            let here = Here {
                app: &app,
                authed: &authed,
                headers: &headers,
                reply,
            };
            let rc = RenderCtx::new(&authed.csrf, &slot.id);
            let url = rc.url(format_args!("a/{}", action.name()));
            let title = rc.msg(Msg::UiConfirmTitle, &[Arg::Msg(action.label())]);
            let back = place.path(&slot.id);
            let mut about = form.about(&rc, address.as_deref());
            if form.confirm.is_some() {
                about.push(rc.msg(error.msg, &error.args));
            }
            let mut kept = form.kept(place.step());
            kept.push((CONFIRM_SET_FIELD, confirmation.token()));
            let asked = Confirm {
                url: &url,
                target: STEP_TARGET,
                title: &title,
                ask: Ask::Count(confirmation.count),
                about: &about,
                fields: &kept,
                back: &back,
            };
            confirming(here, &rc, &back, &asked)
        }
        response => answer(&app, &authed, &headers, &slot, place, Ok(response)).await,
    }
}

async fn accepted(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Arc<Slot>,
    place: Place,
    action: ActionId,
    reply: Reply,
) -> Response {
    if let (ActionId::Run | ActionId::Pipeline, Place::Step(StepId::Preflight)) = (action, place) {
        return reply.redirect(&Place::Step(StepId::Dashboard).path(&slot.id));
    }
    if reply == Reply::Page {
        return see_other(&place.path(&slot.id));
    }
    let notes = vec![note(
        Level::Info,
        Msg::UiActionAccepted,
        Box::new([Arg::Msg(action.label())]),
    )];
    refreshed(app, authed, headers, slot, place, reply, notes).await
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/routes/actions/tests.rs"]
mod tests;
