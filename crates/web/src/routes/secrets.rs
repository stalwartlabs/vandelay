/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;
use vandelay_migrate::flow::api::{ApiError, ApiErrorKind, Secret};
use vandelay_migrate::flow::event::{PromptKind, PromptView};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::Level;
use vandelay_migrate::plan::Plan;

use crate::app::App;
use crate::events::streams::Full;
use crate::projects::{Answered, Slot};
use crate::render::block::notice;
use crate::render::prompt::{self, PROMPTS};
use crate::render::{Ctx, RenderCtx};
use crate::session::Authed;

use super::projects::not_found;
use super::wizard::Reply;
use super::{Aborted, blocking};

#[derive(Deserialize)]
pub struct AnswerForm {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    value: String,
}

pub async fn prompts(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(slot) = app.projects.get(&id) else {
        return not_found(&app, &headers);
    };
    match pending(&app, &slot).await {
        Ok((prompts, plan)) => shown(
            &app,
            &authed,
            &headers,
            &slot,
            &prompts,
            plan.as_ref(),
            None,
        ),
        Err(refused) => refused.into_response(),
    }
}

pub async fn answer(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<AnswerForm>,
) -> Response {
    let AnswerForm {
        prompt,
        key,
        to,
        value,
    } = form;
    let value = Secret::new(value);
    let Some(slot) = app.projects.get(&id) else {
        return not_found(&app, &headers);
    };
    let answered = match prompt.parse::<u64>() {
        Ok(prompt) if !value.expose().is_empty() => {
            match app.streams.pending(&slot.id, slot.hold().into()) {
                Ok(release) => {
                    let worker = slot.clone();
                    let actor = authed.actor();
                    let answered = blocking(move || {
                        let answered = worker.answer(&actor, prompt, &key, &to, value);
                        drop(release);
                        answered
                    });
                    match answered.await {
                        Ok(answered) => answered,
                        Err(aborted) => return aborted.into_response(),
                    }
                }
                Err(Full) => Answered::Failed(Box::new(ApiError::new(
                    ApiErrorKind::Busy,
                    Msg::ErrorBusy,
                    Box::default(),
                ))),
            }
        }
        Ok(_) | Err(_) => Answered::Gone,
    };
    let rc = RenderCtx::new(&authed.csrf, &slot.id);
    let (level, note, again) = match answered {
        Answered::Sent => (
            Level::Info,
            notice::render(&rc, Level::Info, Msg::UiPromptSent, &[]),
            None,
        ),
        Answered::Gone => (
            Level::Error,
            notice::render(&rc, Level::Error, Msg::UiPromptGone, &[]),
            None,
        ),
        Answered::Moved { prompt, plan } => (
            Level::Warn,
            notice::render(&rc, Level::Warn, Msg::UiPromptMoved, &[]),
            Some((prompt, plan)),
        ),
        Answered::Failed(error) => (
            Level::Error,
            notice::render(&rc, Level::Error, error.msg, &error.args),
            None,
        ),
    };
    match Reply::of(&headers) {
        Reply::Fragment => Html(fragment(&rc, level, note, again).into_string()).into_response(),
        Reply::Page => {
            let (prompts, plan) = pending(&app, &slot).await.unwrap_or_default();
            let status = match level {
                Level::Info => StatusCode::OK,
                Level::Warn | Level::Error => StatusCode::CONFLICT,
            };
            let page = shown(
                &app,
                &authed,
                &headers,
                &slot,
                &prompts,
                plan.as_ref(),
                Some(note),
            );
            (status, page).into_response()
        }
    }
}

fn fragment(
    rc: &RenderCtx<'_>,
    level: Level,
    note: Markup,
    again: Option<(Box<PromptView>, Box<Plan>)>,
) -> Markup {
    html! {
        @if level == Level::Info {
            div hx-swap-oob={ "beforeend:#" (PROMPTS) } { (note) }
        } @else {
            (note)
        }
        @if let Some((shown, plan)) = again {
            (prompt::prompt(rc, &shown, Some(&plan)))
        }
    }
}

async fn pending(
    app: &App,
    slot: &Arc<Slot>,
) -> Result<(Vec<PromptView>, Option<Plan>), StatusCode> {
    let Ok(release) = app.streams.pending(&slot.id, slot.hold().into()) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let worker = slot.clone();
    blocking(move || {
        let prompts = worker.prompts();
        let secret = prompts
            .iter()
            .any(|shown| matches!(shown.kind, PromptKind::Secret { .. }));
        drop(release);
        let plan = secret.then(|| worker.shown_plan()).flatten();
        (prompts, plan)
    })
    .await
    .map_err(|Aborted| StatusCode::INTERNAL_SERVER_ERROR)
}

fn shown(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Slot,
    prompts: &[PromptView],
    plan: Option<&Plan>,
    note: Option<Markup>,
) -> Response {
    let mut path = String::with_capacity(16 + slot.id.len());
    let _ = write!(path, "/p/{}/prompts", slot.id);
    let ctx = Ctx::authed(app, headers, &authed.csrf, &path);
    match Reply::of(headers) {
        Reply::Fragment => {
            let rc = RenderCtx::of_ctx(&ctx, &slot.id);
            Html(prompt::sections(&rc, prompts, plan).into_string()).into_response()
        }
        Reply::Page => prompt::page(&ctx, &slot.id, prompts, plan, note).into_response(),
    }
}
