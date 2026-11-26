/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use axum::Form;
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::app::App;
use crate::cookie::Theme;

use super::projects::not_found;

const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const HOME: &str = "/";

pub async fn asset(
    State(app): State<Arc<App>>,
    Path((version, path)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    match app.assets.get(&version, &path) {
        Some(asset) => (
            [
                (CONTENT_TYPE, HeaderValue::from_static(asset.media)),
                (CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE)),
            ],
            asset.body,
        )
            .into_response(),
        None => not_found(&app, &headers),
    }
}

#[derive(Debug, Deserialize)]
pub struct ThemeForm {
    #[serde(default)]
    theme: String,
    #[serde(default)]
    back: String,
}

pub async fn theme(State(app): State<Arc<App>>, Form(form): Form<ThemeForm>) -> Response {
    let theme = Theme::parse(form.theme.as_bytes()).unwrap_or_default();
    let back = local_path(&form.back)
        .and_then(|back| HeaderValue::from_str(back).ok())
        .unwrap_or(HeaderValue::from_static(HOME));
    let Ok(cookie) = HeaderValue::from_str(&theme.set_cookie(app.transport)) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        StatusCode::SEE_OTHER,
        [(LOCATION, back), (SET_COOKIE, cookie)],
    )
        .into_response()
}

pub fn local_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix('/')?;
    (!rest.starts_with(['/', '\\']) && !path.bytes().any(|b| b == b'\\' || b.is_ascii_control()))
        .then_some(path)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/routes/files/tests.rs"]
mod tests;
