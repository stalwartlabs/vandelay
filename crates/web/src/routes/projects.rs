/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use vandelay_migrate::flow::api::{
    ApiError, ApiErrorKind, ProjectEntry, Request, Response as ApiResponse,
};
use vandelay_migrate::flow::id::StepId;
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::value::Origin;
use vandelay_migrate::flow::view::{Block, Issue, Level, StepView};
use vandelay_migrate::plan::Scope;

use crate::app::App;
use crate::render::block::Place;
use crate::render::start::{self, Start};
use crate::render::{Ctx, step};
use crate::session::Authed;

use super::wizard::{self, Reply};
use super::{blocking, see_other};

pub async fn start(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    headers: HeaderMap,
) -> Response {
    if let Some(dir) = app.projects.single() {
        let dir = dir.to_owned();
        let worker = app.clone();
        let draft = authed.draft.clone();
        return match blocking(move || worker.projects.open(&draft, dir)).await {
            Ok(Ok((_, entry))) => see_other(&entry_path(&entry)),
            Ok(Err(error)) => failed(&app, &authed, &headers, &error),
            Err(aborted) => aborted.into_response(),
        };
    }
    listing(&app, &authed, &headers, None).await
}

async fn listing(
    app: &Arc<App>,
    authed: &Authed,
    headers: &HeaderMap,
    error: Option<&ApiError>,
) -> Response {
    let draft = authed.draft.clone();
    let projects = match blocking(move || draft.request(Request::Projects)).await {
        Ok(ApiResponse::Projects(projects)) => projects,
        Ok(ApiResponse::Error(error)) => return failed(app, authed, headers, &error),
        Ok(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(aborted) => return aborted.into_response(),
    };
    let ctx = Ctx::authed(app, headers, &authed.csrf, "/");
    let status = match error {
        Some(_) => StatusCode::UNPROCESSABLE_ENTITY,
        None => StatusCode::OK,
    };
    let page = start::page(
        &ctx,
        &Start {
            root: app.projects.root(),
            projects: &projects,
            error,
        },
    );
    (status, page).into_response()
}

#[derive(Debug, Deserialize)]
pub struct CreateForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    scope: String,
}

pub async fn create(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    headers: HeaderMap,
    Form(form): Form<CreateForm>,
) -> Response {
    let Some(root) = app.projects.root() else {
        return not_found(&app, &headers);
    };
    let name = form.name.trim();
    let Some(scope) = Scope::parse(&form.scope).filter(|_| !name.is_empty()) else {
        let error = ApiError::new(ApiErrorKind::Usage, Msg::UiRequestRefused, Box::default());
        return listing(&app, &authed, &headers, Some(&error)).await;
    };
    let dir = root.join(name);
    let worker = app.clone();
    let draft = authed.draft.clone();
    let created = blocking(move || {
        draft.create(dir, scope).and_then(|(session, entry)| {
            worker.projects.register(session, &entry)?;
            Ok(entry)
        })
    })
    .await;
    match created {
        Ok(Ok(entry)) => see_other(&entry_path(&entry)),
        Ok(Err(error)) => listing(&app, &authed, &headers, Some(&error)).await,
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn open(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let worker = app.clone();
    let draft = authed.draft.clone();
    let opened = blocking(move || {
        let projects = match draft.request(Request::Projects) {
            ApiResponse::Projects(projects) => projects,
            ApiResponse::Error(error) => return Some(Err(*error)),
            _ => return None,
        };
        let mut matching = projects.into_iter().filter(|entry| *entry.id == *id);
        let entry = matching.next()?;
        if matching.next().is_some() {
            return Some(Err(ApiError::new(
                ApiErrorKind::Refused,
                Msg::UiProjectIdDuplicate,
                Box::default(),
            )));
        }
        Some(
            worker
                .projects
                .open(&draft, entry.dir)
                .map(|(_, entry)| entry),
        )
    })
    .await;
    match opened {
        Ok(Some(Ok(entry))) => see_other(&entry_path(&entry)),
        Ok(Some(Err(error))) => failed(&app, &authed, &headers, &error),
        Ok(None) => not_found(&app, &headers),
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn root(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if app.projects.get(&id).is_none() {
        return not_found(&app, &headers);
    }
    let draft = authed.draft.clone();
    let found = blocking(move || match draft.request(Request::Projects) {
        ApiResponse::Projects(projects) => projects.into_iter().find(|entry| *entry.id == *id),
        _ => None,
    })
    .await;
    match found {
        Ok(Some(entry)) => see_other(&entry_path(&entry)),
        Ok(None) => see_other("/"),
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn step(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, step)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (Some(step), Some(slot)) = (StepId::from_name(step.as_bytes()), app.projects.get(&id))
    else {
        return not_found(&app, &headers);
    };
    match wizard::ask(&slot, authed.actor(), Request::Step { step }).await {
        Ok(ApiResponse::Step(mut view)) => {
            quiet_untouched(&mut view);
            wizard::shown(&app, &authed, &headers, &slot, &view, Reply::Page).await
        }
        Ok(ApiResponse::Error(error)) => failed(&app, &authed, &headers, &error),
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(aborted) => aborted.into_response(),
    }
}

fn quiet_untouched(view: &mut StepView) {
    let touched = view.blocks.iter().any(|block| match block {
        Block::Fields { fields, .. } => fields
            .iter()
            .any(|field| !matches!(field.origin, Origin::Default)),
        _ => false,
    });
    if touched {
        return;
    }
    let warned = |found: &Issue| found.level == Level::Warn && found.field.is_some();
    view.issues.retain(|found| !warned(found));
    for block in &mut view.blocks {
        if let Block::Fields { fields, .. } = block {
            for field in fields {
                if field.issue.as_ref().is_some_and(warned) {
                    field.issue = None;
                }
            }
        }
    }
}

pub(super) fn failed(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    error: &ApiError,
) -> Response {
    let ctx = Ctx::authed(app, headers, &authed.csrf, "/");
    (status_of(error.kind), step::error(&ctx, error)).into_response()
}

pub(super) fn not_found(app: &App, headers: &HeaderMap) -> Response {
    (
        StatusCode::NOT_FOUND,
        step::not_found(&Ctx::anonymous(app, headers)),
    )
        .into_response()
}

fn entry_path(entry: &ProjectEntry) -> String {
    Place::Step(entry.step).path(&entry.id)
}

pub(super) const fn status_of(kind: ApiErrorKind) -> StatusCode {
    match kind {
        ApiErrorKind::NotFound => StatusCode::NOT_FOUND,
        ApiErrorKind::Usage | ApiErrorKind::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        ApiErrorKind::Busy | ApiErrorKind::Locked | ApiErrorKind::Refused => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
