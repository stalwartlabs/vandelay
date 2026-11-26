/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod account;
mod actions;
mod downloads;
mod events;
mod files;
mod login;
mod plan;
mod projects;
mod secrets;
mod tables;
mod unlock;
mod wizard;

use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::LOCATION;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};

use crate::app::App;
use crate::guard::{self, FORM_LIMIT, UPLOAD_LIMIT};

pub fn router(app: Arc<App>) -> Router {
    let protected = Router::new()
        .route("/", get(projects::start))
        .route("/projects", post(projects::create))
        .route("/projects/{id}/open", post(projects::open))
        .route("/p/{id}", get(projects::root))
        .route("/p/{id}/", get(projects::root))
        .route("/p/{id}/s/{step}", get(projects::step).post(wizard::edit))
        .route("/p/{id}/detect", post(wizard::detect))
        .route("/p/{id}/test/{what}", post(wizard::test))
        .route("/p/{id}/plan", get(plan::download))
        .route(
            "/p/{id}/plan/upload",
            post(plan::upload).layer(DefaultBodyLimit::max(UPLOAD_LIMIT)),
        )
        .route("/p/{id}/plan/reload", post(plan::reload))
        .route("/p/{id}/plan/discard", post(plan::discard))
        .route("/p/{id}/t/{table}", get(tables::table))
        .route("/p/{id}/t/{table}/selection", post(tables::select))
        .route("/p/{id}/a/{action}", post(actions::act))
        .route("/p/{id}/accounts/{account}", get(account::page))
        .route("/p/{id}/accounts/{account}/log", get(account::log))
        .route(
            "/p/{id}/accounts/{account}/inspect/{view}",
            get(account::inspect),
        )
        .route("/p/{id}/accounts/{account}/override", post(account::save))
        .route(
            "/p/{id}/reports/{file}",
            get(downloads::latest)
                .head(downloads::head)
                .layer(from_fn_with_state(app.clone(), guard::fetched)),
        )
        .route(
            "/p/{id}/downloads/{kind}",
            get(downloads::file)
                .head(downloads::head)
                .post(downloads::passwords)
                .layer(from_fn_with_state(app.clone(), guard::fetched)),
        )
        .route("/p/{id}/unlock", post(unlock::unlock))
        .route("/p/{id}/events", get(events::events))
        .route("/p/{id}/prompts", get(secrets::prompts))
        .route("/p/{id}/secrets", post(secrets::answer))
        .route("/logout", post(login::logout))
        .route_layer(from_fn_with_state(app.clone(), guard::session));
    Router::new()
        .route("/login", get(login::page).post(login::submit))
        .route("/assets/{version}/{*path}", get(files::asset))
        .route("/theme", post(files::theme))
        .merge(protected)
        .fallback(not_found)
        .layer(from_fn_with_state(app.clone(), guard::origin))
        .layer(DefaultBodyLimit::max(FORM_LIMIT))
        .layer(from_fn(guard::deadline))
        .layer(from_fn(guard::htmx))
        .layer(from_fn(guard::headers))
        .with_state(app)
}

async fn not_found(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    projects::not_found(&app, &headers)
}

fn see_other(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(value) => (StatusCode::SEE_OTHER, [(LOCATION, value)]).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(Debug, Clone, Copy)]
struct Aborted;

impl IntoResponse for Aborted {
    fn into_response(self) -> Response {
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Aborted> {
    tokio::task::spawn_blocking(work).await.map_err(|_| Aborted)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/routes/tests.rs"]
mod tests;
