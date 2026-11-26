/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, LOCATION, ORIGIN, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::time::timeout;
use url::form_urlencoded;
use vandelay_migrate::flow::msg::Msg;

use crate::app::App;
use crate::auth;
use crate::cookie;
use crate::render::{self, Ctx};

pub const CSRF_HEADER: &str = "x-vandelay-csrf";
pub const CSRF_FIELD: &str = "csrf";
pub const FORM_LIMIT: usize = 1 << 20;
pub const PLAN_LIMIT: usize = 4 << 20;
pub const UPLOAD_LIMIT: usize = 3 * PLAN_LIMIT + FORM_LIMIT;
const UPLOAD_PATH: &str = "/plan/upload";
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const TEST_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const PROJECT_PREFIX: &str = "/p/";
const TEST_SEGMENT: &str = "test/";
const FORM_TYPE: &[u8] = b"application/x-www-form-urlencoded";
pub const HX_REQUEST: &str = "hx-request";
const HX_REDIRECT: HeaderName = HeaderName::from_static("hx-redirect");
const HX_REFRESH: HeaderName = HeaderName::from_static("hx-refresh");
const SEC_FETCH_SITE: &str = "sec-fetch-site";
const LOGIN: &str = "/login";

pub const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
     connect-src 'self'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'; object-src 'none'";
const NO_STORE: &str = "no-store";
const COOP: HeaderName = HeaderName::from_static("cross-origin-opener-policy");
const CORP: HeaderName = HeaderName::from_static("cross-origin-resource-policy");
const PERMISSIONS: HeaderName = HeaderName::from_static("permissions-policy");
const PERMISSIONS_NONE: &str = "camera=(), microphone=(), geolocation=(), payment=(), usb=()";

pub async fn headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let fixed = [
        (CONTENT_SECURITY_POLICY, CSP),
        (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (REFERRER_POLICY, "same-origin"),
        (X_FRAME_OPTIONS, "DENY"),
        (COOP, "same-origin"),
        (CORP, "same-origin"),
        (PERMISSIONS, PERMISSIONS_NONE),
    ];
    for (name, value) in fixed {
        headers.insert(name, HeaderValue::from_static(value));
    }
    if !headers.contains_key(CACHE_CONTROL) {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
    }
    response
}

pub async fn htmx(request: Request, next: Next) -> Response {
    let htmx = request.headers().contains_key(HX_REQUEST);
    let mut response = next.run(request).await;
    let status = response.status();
    let headers = response.headers_mut();
    if htmx
        && (status.is_client_error() || status.is_server_error())
        && !headers.contains_key(HX_REDIRECT)
    {
        headers.insert(HX_REFRESH, HeaderValue::from_static("true"));
    }
    response
}

pub fn time_limit(path: &str) -> Duration {
    let test = path
        .strip_prefix(PROJECT_PREFIX)
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(_, rest)| rest.starts_with(TEST_SEGMENT));
    match test {
        true => TEST_TIMEOUT,
        false => REQUEST_TIMEOUT,
    }
}

pub async fn deadline(request: Request, next: Next) -> Response {
    let limit = time_limit(request.uri().path());
    match timeout(limit, next.run(request)).await {
        Ok(response) => response,
        Err(_) => refused(StatusCode::REQUEST_TIMEOUT),
    }
}

pub const fn is_safe(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
}

pub async fn origin(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host_ok = headers
        .get(HOST)
        .is_some_and(|host| app.config.origins.host(host.as_bytes()));
    if !host_ok {
        return refused(StatusCode::MISDIRECTED_REQUEST);
    }
    if !is_safe(request.method()) && !same_origin(&app, headers) {
        return refused(StatusCode::FORBIDDEN);
    }
    next.run(request).await
}

fn same_origin(app: &App, headers: &HeaderMap) -> bool {
    if let Some(origin) = headers.get(ORIGIN) {
        return app.config.origins.origin(origin.as_bytes());
    }
    headers
        .get(SEC_FETCH_SITE)
        .is_none_or(|site| matches!(site.as_bytes(), b"same-origin" | b"none"))
}

pub async fn fetched(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    if !same_origin(&app, request.headers()) {
        return refused(StatusCode::FORBIDDEN);
    }
    next.run(request).await
}

fn refused(status: StatusCode) -> Response {
    let text = Msg::UiRequestRefused.render(Default::default(), &[]);
    (status, [(CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

pub async fn session(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let authed = cookie::find(headers, app.transport.session_name())
        .and_then(|value| app.sessions.lookup(value, Instant::now()));
    let Some(authed) = authed else {
        return unauthenticated(&app, &request);
    };
    let (parts, body) = request.into_parts();
    let request = if is_safe(&parts.method) {
        Request::from_parts(parts, body)
    } else {
        match parts.headers.get(CSRF_HEADER) {
            Some(offered) if auth::same(offered.as_bytes(), authed.csrf.as_bytes()) => {
                Request::from_parts(parts, body)
            }
            Some(_) => return refused(StatusCode::FORBIDDEN),
            None => {
                let form = parts
                    .headers
                    .get(CONTENT_TYPE)
                    .is_some_and(|value| value.as_bytes().starts_with(FORM_TYPE));
                if !form {
                    return refused(StatusCode::FORBIDDEN);
                }
                let limit = match parts.uri.path().ends_with(UPLOAD_PATH) {
                    true => UPLOAD_LIMIT,
                    false => FORM_LIMIT,
                };
                let Ok(bytes) = to_bytes(body, limit).await else {
                    return refused(StatusCode::PAYLOAD_TOO_LARGE);
                };
                let offered = form_urlencoded::parse(&bytes)
                    .find_map(|(key, value)| (key == CSRF_FIELD).then_some(value));
                if !offered
                    .is_some_and(|offered| auth::same(offered.as_bytes(), authed.csrf.as_bytes()))
                {
                    return refused(StatusCode::FORBIDDEN);
                }
                Request::from_parts(parts, Body::from(bytes))
            }
        }
    };
    let mut request = request;
    request.extensions_mut().insert(authed);
    next.run(request).await
}

fn unauthenticated(app: &App, request: &Request) -> Response {
    if request.headers().contains_key(HX_REQUEST) {
        return (
            StatusCode::UNAUTHORIZED,
            [(HX_REDIRECT, HeaderValue::from_static(LOGIN))],
        )
            .into_response();
    }
    if is_safe(request.method()) {
        return (
            StatusCode::SEE_OTHER,
            [(LOCATION, HeaderValue::from_static(LOGIN))],
        )
            .into_response();
    }
    let ctx = Ctx::anonymous(app, request.headers());
    (
        StatusCode::UNAUTHORIZED,
        render::login::page(
            &ctx,
            app.config.password.is_some(),
            Some(Msg::UiSessionExpired),
        ),
    )
        .into_response()
}
