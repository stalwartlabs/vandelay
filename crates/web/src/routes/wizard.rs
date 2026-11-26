/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::mem;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use vandelay_migrate::flow::api::{Actor, ApiError, Request, Response as ApiResponse};
use vandelay_migrate::flow::fields::FieldId;
use vandelay_migrate::flow::id::{StepId, TableId, TestId};
use vandelay_migrate::flow::msg::{Arg, Args, Msg};
use vandelay_migrate::flow::value::{FieldEdit, Kind, Value};
use vandelay_migrate::flow::view::{Block, Issue, Level, StepView};

use crate::app::App;
use crate::guard::HX_REQUEST;
use crate::projects::{Hold, Slot};
use crate::render::block::actions::{STEP_FIELD, SURE_FIELD};
use crate::render::block::{Place, STEP_BODY};
use crate::render::confirm::{Ask, Confirm, sure};
use crate::render::{Ctx, RenderCtx, step};
use crate::session::Authed;

use super::projects::{failed, not_found};
use super::tables::{Here, confirming, selected_count};
use super::{Aborted, blocking, see_other};

const HX_REDIRECT: &str = "hx-redirect";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Page,
    Fragment,
}

impl Reply {
    pub fn of(headers: &HeaderMap) -> Reply {
        match headers.contains_key(HX_REQUEST) {
            true => Reply::Fragment,
            false => Reply::Page,
        }
    }

    pub fn redirect(self, location: &str) -> Response {
        match (self, HeaderValue::from_str(location)) {
            (Reply::Page, _) => see_other(location),
            (Reply::Fragment, Ok(location)) => [(HX_REDIRECT, location)].into_response(),
            (Reply::Fragment, Err(_)) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settle {
    Swap,
    Reload,
}

#[derive(Debug, Deserialize)]
pub struct StepForm {
    #[serde(default)]
    pub(super) step: String,
}

pub async fn ask(slot: &Arc<Slot>, actor: Actor, request: Request) -> Result<ApiResponse, Aborted> {
    let worker = slot.clone();
    blocking(move || worker.request(&actor, request)).await
}

pub fn edits(pairs: Vec<(String, String)>) -> Vec<FieldEdit> {
    let mut edits: Vec<FieldEdit> = Vec::new();
    for (name, raw) in pairs {
        let Some(field) = FieldId::from_key(name.as_bytes()) else {
            continue;
        };
        if field.spec().kind == Kind::Secret && raw.trim().is_empty() {
            continue;
        }
        let value = Value::Text(raw.into_boxed_str());
        match edits.iter_mut().find(|edit| edit.field == field) {
            Some(edit) => edit.value = value,
            None => edits.push(FieldEdit { field, value }),
        }
    }
    edits
}

pub async fn edit(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, step)): Path<(String, String)>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let (Some(place), Some(slot)) = (Place::parse(&step, None), app.projects.get(&id)) else {
        return not_found(&app, &headers);
    };
    let asked = pairs
        .iter()
        .any(|(name, value)| name == SURE_FIELD && sure(value));
    let typed = edits(pairs);
    if !asked {
        let here = Here {
            app: &app,
            authed: &authed,
            headers: &headers,
            reply: Reply::of(&headers),
        };
        if let Some(asking) = untick_first(here, &slot, place, &typed).await {
            return asking;
        }
    }
    save(&app, &authed, &headers, &slot, place, typed, Settle::Swap).await
}

pub(super) async fn untick_first(
    here: Here<'_>,
    slot: &Arc<Slot>,
    place: Place,
    edits: &[FieldEdit],
) -> Option<Response> {
    if place.step() != StepId::Accounts
        || slot.hold() == Hold::Free
        || FieldEdit::posted_select_all(edits) != Some(false)
    {
        return None;
    }
    match ask(slot, here.authed.actor(), place.request()).await {
        Ok(ApiResponse::Step(view)) => view.untick_asks(edits).map(|selected| {
            let staying = view.blocks.iter().find_map(|block| match block {
                Block::Notice {
                    msg: Msg::NoticeSelectAllShown | Msg::NoticeSelectAllUntick,
                    args,
                    ..
                } => match args.get(1) {
                    Some(Arg::Count(staying)) if *staying > 0 => Some(*staying),
                    _ => None,
                },
                _ => None,
            });
            ask_untick(here, slot, place, edits, selected, staying)
        }),
        Ok(_) => None,
        Err(aborted) => Some(aborted.into_response()),
    }
}

pub(super) async fn save(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Arc<Slot>,
    place: Place,
    edits: Vec<FieldEdit>,
    settle: Settle,
) -> Response {
    let step = place.step();
    let reply = Reply::of(headers);
    let worker = slot.clone();
    let actor = authed.actor();
    let (response, selected) = match blocking(move || {
        let response = worker.edit(&actor, step, edits);
        let selected = match (&response, step) {
            (ApiResponse::Step(view), StepId::Accounts) if !view.has_error() => {
                selected_count(&worker, &actor, TableId::Accounts)
            }
            _ => None,
        };
        (response, selected)
    })
    .await
    {
        Ok(answered) => answered,
        Err(aborted) => return aborted.into_response(),
    };
    match response {
        ApiResponse::Step(mut view) => {
            let warned = view
                .issues
                .iter()
                .any(|found| found.msg == Msg::IssueApplyWarning);
            if !warned && (reply == Reply::Page || settle == Settle::Reload) {
                return reply.redirect(&place.path(&slot.id));
            }
            if !view.has_error() {
                let saved = match selected {
                    Some(count) => note(
                        Level::Info,
                        Msg::UiSavedSelection,
                        Box::new([Arg::Count(count)]),
                    ),
                    None => note(Level::Info, view.saved_msg(), Box::default()),
                };
                view.issues.push(saved);
            }
            posted(app, authed, headers, slot, &view, reply).await
        }
        ApiResponse::Error(error) => {
            refreshed(
                app,
                authed,
                headers,
                slot,
                place,
                reply,
                vec![refusal(&error, slot)],
            )
            .await
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn ask_untick(
    here: Here<'_>,
    slot: &Slot,
    place: Place,
    edits: &[FieldEdit],
    selected: u64,
    staying: Option<u64>,
) -> Response {
    let rc = RenderCtx::new(&here.authed.csrf, &slot.id);
    let url = place.path(&slot.id);
    let mut target = String::with_capacity(STEP_BODY.len() + 1);
    target.push('#');
    target.push_str(STEP_BODY);
    let title = match selected {
        1 => rc.msg(Msg::UiConfirmUntickAllOne, &[]),
        _ => rc.msg(Msg::UiConfirmUntickAll, &[Arg::Count(selected)]),
    };
    let fields: Vec<(&'static str, String)> = edits
        .iter()
        .filter_map(|edit| match &edit.value {
            Value::Text(text) => Some((edit.field.spec().key, text.to_string())),
            _ => None,
        })
        .collect();
    let about = staying.map(|staying| rc.msg(Msg::UiConfirmUntickStaying, &[Arg::Count(staying)]));
    let asked = Confirm {
        url: &url,
        target: &target,
        title: &title,
        ask: Ask::Yes,
        about: about.as_slice(),
        fields: &fields,
        back: &url,
    };
    confirming(here, &rc, &url, &asked)
}

pub async fn detect(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(mut pairs): Form<Vec<(String, String)>>,
) -> Response {
    let mut step = None;
    let mut input = String::new();
    pairs.retain_mut(|(name, value)| {
        hashify::fnc_map!(name.as_bytes(),
            "step" => {
                step = StepId::from_name(value.as_bytes());
                false
            },
            "input" => {
                input = mem::take(value);
                false
            },
            _ => !value.trim().is_empty()
        )
    });
    let Some(slot) = app.projects.get(&id) else {
        return not_found(&app, &headers);
    };
    let Some((step, side)) = step.and_then(|step| step.detect_side().map(|side| (step, side)))
    else {
        return not_found(&app, &headers);
    };
    if slot.hold().runs() {
        let notes = vec![note(Level::Error, Msg::UiDetectUnavailable, Box::default())];
        return refreshed(
            &app,
            &authed,
            &headers,
            &slot,
            Place::Step(step),
            Reply::of(&headers),
            notes,
        )
        .await;
    }
    let typed = edits(pairs);
    if !typed.is_empty() {
        let worker = slot.clone();
        let actor = authed.actor();
        match blocking(move || worker.edit(&actor, step, typed)).await {
            Ok(ApiResponse::Step(_)) => {}
            Ok(ApiResponse::Error(error)) => {
                let notes = vec![refusal(&error, &slot)];
                let reply = Reply::of(&headers);
                let place = Place::Step(step);
                return refreshed(&app, &authed, &headers, &slot, place, reply, notes).await;
            }
            Ok(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            Err(aborted) => return aborted.into_response(),
        }
    }
    let request = Request::Detect {
        input: input.into_boxed_str(),
        side,
    };
    let answered = ask(&slot, authed.actor(), request).await;
    answer(&app, &authed, &headers, &slot, Place::Step(step), answered).await
}

pub async fn test(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, what)): Path<(String, String)>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let posted_step = pairs
        .iter()
        .find_map(|(name, value)| (name == STEP_FIELD).then(|| StepId::from_name(value.as_bytes())))
        .flatten();
    let what = TestId::from_name(what.as_bytes()).filter(|what| posted_step == Some(what.step()));
    let (Some(slot), Some(what)) = (app.projects.get(&id), what) else {
        return not_found(&app, &headers);
    };
    let step = what.step();
    let typed = edits(pairs);
    if !typed.is_empty() {
        let worker = slot.clone();
        let actor = authed.actor();
        let reply = Reply::of(&headers);
        let place = Place::Step(step);
        match blocking(move || worker.edit(&actor, step, typed)).await {
            Ok(ApiResponse::Step(view)) if !view.has_error() => {}
            Ok(ApiResponse::Step(view)) => {
                return posted(&app, &authed, &headers, &slot, &view, reply).await;
            }
            Ok(ApiResponse::Error(error)) => {
                let notes = vec![refusal(&error, &slot)];
                return refreshed(&app, &authed, &headers, &slot, place, reply, notes).await;
            }
            Ok(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            Err(aborted) => return aborted.into_response(),
        }
    }
    let answered = ask(&slot, authed.actor(), Request::Test { what }).await;
    answer(&app, &authed, &headers, &slot, Place::Step(step), answered).await
}

pub(super) async fn answer(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Arc<Slot>,
    place: Place,
    answered: Result<ApiResponse, Aborted>,
) -> Response {
    let reply = Reply::of(headers);
    let notes = match answered {
        Ok(ApiResponse::Step(view)) => {
            return posted(app, authed, headers, slot, &view, reply).await;
        }
        Ok(ApiResponse::Done { warnings }) if warnings.is_empty() && reply == Reply::Page => {
            return see_other(&place.path(&slot.id));
        }
        Ok(ApiResponse::Done { warnings }) => match warnings.is_empty() {
            true => vec![note(Level::Info, Msg::UiSaved, Box::default())],
            false => warnings
                .into_vec()
                .into_iter()
                .map(|text| {
                    note(
                        Level::Warn,
                        Msg::IssueApplyWarning,
                        Box::new([Arg::Text(text)]),
                    )
                })
                .collect(),
        },
        Ok(ApiResponse::Error(error)) => vec![refusal(&error, slot)],
        Ok(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(aborted) => return aborted.into_response(),
    };
    refreshed(app, authed, headers, slot, place, reply, notes).await
}

pub(super) async fn refreshed(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Arc<Slot>,
    place: Place,
    reply: Reply,
    issues: Vec<Issue>,
) -> Response {
    match ask(slot, authed.actor(), place.request()).await {
        Ok(ApiResponse::Step(mut view)) => {
            view.issues.splice(0..0, issues);
            posted(app, authed, headers, slot, &view, reply).await
        }
        Ok(ApiResponse::Error(error)) => failed(app, authed, headers, &error),
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn shown(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Arc<Slot>,
    view: &StepView,
    reply: Reply,
) -> Response {
    let path = Place::of(view).path(&slot.id);
    match reply {
        Reply::Fragment => {
            let ctx = Ctx::authed(app, headers, &authed.csrf, &path);
            Html(step::fragment(&ctx, &slot.id, view, slot.hold()).into_string()).into_response()
        }
        Reply::Page => {
            let worker = slot.clone();
            let (hold, unlockable) = match blocking(move || worker.head()).await {
                Ok(head) => head,
                Err(aborted) => return aborted.into_response(),
            };
            let ctx = Ctx::authed(app, headers, &authed.csrf, &path);
            step::page(&ctx, &slot.id, view, slot.scope(), hold, unlockable).into_response()
        }
    }
}

async fn posted(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Arc<Slot>,
    view: &StepView,
    reply: Reply,
) -> Response {
    let failed = view.has_error();
    let status = match (reply, failed) {
        (Reply::Page, true) => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::OK,
    };
    (status, shown(app, authed, headers, slot, view, reply).await).into_response()
}

pub(super) fn refusal(error: &ApiError, slot: &Slot) -> Issue {
    match error.msg {
        Msg::ErrorNeedsRunner if slot.hold() == Hold::Free => {
            note(Level::Error, Msg::UiNeedsUnlock, Box::default())
        }
        msg => note(Level::Error, msg, error.args.clone()),
    }
}

pub(super) const fn note(level: Level, msg: Msg, args: Args) -> Issue {
    Issue {
        field: None,
        level,
        msg,
        args,
    }
}
