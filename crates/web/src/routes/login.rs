/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::header::{LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use tokio::time::sleep;
use vandelay_migrate::flow::msg::Msg;
use zeroize::Zeroizing;

use crate::app::App;
use crate::cookie;
use crate::render::{Ctx, login};
use crate::session::Authed;

const FAILED_LOGIN_DELAY: Duration = Duration::from_secs(1);
const AFTER_LOGIN: &str = "/";
const AFTER_LOGOUT: &str = "/login";

pub async fn page(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    login::page(
        &Ctx::anonymous(&app, &headers),
        app.config.password.is_some(),
        None,
    )
    .into_response()
}

#[derive(Deserialize)]
pub struct LoginForm {
    #[serde(default)]
    token: String,
    #[serde(default)]
    password: String,
}

pub async fn submit(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let token = Zeroizing::new(form.token);
    let password = Zeroizing::new(form.password);
    let Ok(gate) = app.login_gate.try_lock() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let accepted = (!token.is_empty() && app.token.consume(&token))
        || (!password.is_empty()
            && app
                .config
                .password
                .as_ref()
                .is_some_and(|hash| hash.matches(password.as_bytes())));
    if !accepted {
        sleep(FAILED_LOGIN_DELAY).await;
        drop(gate);
        let ctx = Ctx::anonymous(&app, &headers);
        return (
            StatusCode::UNAUTHORIZED,
            login::page(
                &ctx,
                app.config.password.is_some(),
                Some(Msg::UiLoginFailed),
            ),
        )
            .into_response();
    }
    app.token.retire();
    drop(gate);
    let now = Instant::now();
    if let Some(previous) = cookie::find(&headers, app.transport.session_name())
        .and_then(|value| app.sessions.lookup(value, now))
    {
        app.sessions.remove(&previous);
    }
    let created = match app.sessions.create(now, app.projects.draft()) {
        Ok(created) => created,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let Ok(cookie) = HeaderValue::from_str(&app.transport.session_cookie(&created.cookie)) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        StatusCode::SEE_OTHER,
        [
            (LOCATION, HeaderValue::from_static(AFTER_LOGIN)),
            (SET_COOKIE, cookie),
        ],
    )
        .into_response()
}

pub async fn logout(State(app): State<Arc<App>>, Extension(authed): Extension<Authed>) -> Response {
    app.sessions.remove(&authed);
    let Ok(cookie) = HeaderValue::from_str(&app.transport.clear_session()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        StatusCode::SEE_OTHER,
        [
            (LOCATION, HeaderValue::from_static(AFTER_LOGOUT)),
            (SET_COOKIE, cookie),
        ],
    )
        .into_response()
}
