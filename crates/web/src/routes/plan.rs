/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use vandelay_migrate::flow::api::{ApiError, ApiErrorKind, Request, Response as ApiResponse};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::view::Level;
use vandelay_migrate::project::ProjectDir;
use vandelay_migrate::text::ExactText;

use crate::app::App;
use crate::guard::PLAN_LIMIT;
use crate::render::block::Place;
use crate::session::Authed;

use super::blocking;
use super::projects::{failed, not_found};
use super::wizard::{Reply, StepForm, answer, note, refreshed};

const PLAN_READ: u64 = PLAN_LIMIT as u64 + 1;
const PLAN_TYPE: &str = "application/toml; charset=utf-8";
const PLAN_TOO_LARGE: &str = "plan.toml is larger than 4 MiB";
const PLAN_DISPOSITION: &str = "attachment; filename=\"plan.toml\"";

#[derive(Debug, Deserialize)]
pub struct UploadForm {
    #[serde(default)]
    step: String,
    #[serde(default)]
    plan: String,
}

pub async fn reload(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<StepForm>,
) -> Response {
    plan_request(app, authed, id, headers, form, Request::ReloadPlan).await
}

pub async fn discard(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<StepForm>,
) -> Response {
    plan_request(app, authed, id, headers, form, Request::DiscardPlanChanges).await
}

async fn plan_request(
    app: Arc<App>,
    authed: Authed,
    id: String,
    headers: HeaderMap,
    form: StepForm,
    request: Request,
) -> Response {
    let (Some(slot), Some(place)) = (app.projects.get(&id), Place::parse(&form.step, None)) else {
        return not_found(&app, &headers);
    };
    let worker = slot.clone();
    let actor = authed.actor();
    let answered = blocking(move || worker.write(&actor, request)).await;
    answer(&app, &authed, &headers, &slot, place, answered).await
}

pub async fn download(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(slot) = app.projects.get(&id) else {
        return not_found(&app, &headers);
    };
    let path = ProjectDir::new(&slot.dir).plan();
    let read = blocking(move || {
        let mut bytes = Vec::new();
        File::open(&path)
            .and_then(|file| file.take(PLAN_READ).read_to_end(&mut bytes))
            .map(|_| bytes)
    })
    .await;
    match read {
        Ok(Ok(bytes)) if bytes.len() <= PLAN_LIMIT => (
            [
                (CONTENT_TYPE, PLAN_TYPE),
                (CONTENT_DISPOSITION, PLAN_DISPOSITION),
            ],
            bytes,
        )
            .into_response(),
        Ok(Ok(_)) => {
            let error = engine_error(PLAN_TOO_LARGE.into());
            failed(&app, &authed, &headers, &error)
        }
        Ok(Err(error)) if error.kind() == ErrorKind::NotFound => not_found(&app, &headers),
        Ok(Err(error)) => {
            let error = engine_error(ExactText::boxed(&error));
            failed(&app, &authed, &headers, &error)
        }
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn upload(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(form): Form<UploadForm>,
) -> Response {
    let (Some(slot), Some(place)) = (app.projects.get(&id), Place::parse(&form.step, None)) else {
        return not_found(&app, &headers);
    };
    let plan = match form.plan.contains('\r') {
        true => form.plan.replace("\r\n", "\n"),
        false => form.plan,
    };
    let answered = match plan.len() > PLAN_LIMIT {
        true => Ok(ApiResponse::Error(Box::new(engine_error(
            PLAN_TOO_LARGE.into(),
        )))),
        false => {
            let worker = slot.clone();
            let actor = authed.actor();
            blocking(move || worker.upload(&actor, &plan)).await
        }
    };
    let reply = Reply::of(&headers);
    match answered {
        Ok(ApiResponse::Done { warnings }) if warnings.is_empty() && reply == Reply::Fragment => {
            let notes = vec![note(Level::Info, Msg::UiPlanUploaded, Box::default())];
            refreshed(&app, &authed, &headers, &slot, place, reply, notes).await
        }
        answered => answer(&app, &authed, &headers, &slot, place, answered).await,
    }
}

pub(super) fn engine_error(text: Box<str>) -> ApiError {
    ApiError::new(
        ApiErrorKind::Internal,
        Msg::ErrorEngine,
        Box::new([Arg::Text(text)]),
    )
}
