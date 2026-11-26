/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use vandelay_migrate::flow::api::{
    AccountRef, LogLine, OverrideEdit, OverrideKey, Request, Response as ApiResponse,
};
use vandelay_migrate::flow::value::{Kind, Value};

use crate::app::App;
use crate::render::block::overrides::WAS_PREFIX;
use crate::render::block::{Place, account_id};
use crate::render::log::{self, TILE_TARGET, Tail};
use crate::render::preview::{self, Body, Shown, View};
use crate::render::table::OUTER_AT_ONCE;
use crate::render::{Ctx, RenderCtx};
use crate::session::Authed;

use super::blocking;
use super::projects::{failed, not_found, status_of};
use super::tables::{HX_RESWAP, HX_RETARGET};
use super::wizard::{self, Reply, answer, ask};

const KEYS: usize = OverrideKey::ALL.len();

#[derive(Debug, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    after: String,
}

#[derive(Debug, Deserialize)]
pub struct InspectQuery {
    #[serde(default)]
    page: String,
}

pub async fn page(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, account)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (Some(account), Some(slot)) = (account_id(&account), app.projects.get(&id)) else {
        return not_found(&app, &headers);
    };
    match ask(&slot, authed.actor(), Place::Account(account).request()).await {
        Ok(ApiResponse::Step(view)) => {
            wizard::shown(&app, &authed, &headers, &slot, &view, Reply::Page).await
        }
        Ok(ApiResponse::Error(error)) => failed(&app, &authed, &headers, &error),
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn log(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, account)): Path<(String, String)>,
    Query(query): Query<LogQuery>,
    headers: HeaderMap,
) -> Response {
    let (Some(account), Some(slot)) = (account_id(&account), app.projects.get(&id)) else {
        return not_found(&app, &headers);
    };
    let after = query.after.parse::<u64>().unwrap_or(0);
    let request = Request::AccountLog {
        id: AccountRef::Id(account),
        after,
    };
    let (lines, next, error) = match ask(&slot, authed.actor(), request).await {
        Ok(ApiResponse::Log { lines, next }) => (lines, next, None),
        Ok(ApiResponse::Error(error)) => (Vec::new(), after, Some(error)),
        Ok(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(aborted) => return aborted.into_response(),
    };
    let tail = Tail {
        account,
        lines: &lines,
        after,
        next,
        error: error.as_deref(),
    };
    let rc = RenderCtx::new(&authed.csrf, &slot.id);
    match Reply::of(&headers) {
        Reply::Page => {
            let status = tail
                .error
                .map_or(StatusCode::OK, |error| status_of(error.kind));
            let path = log::url(&rc, account, after);
            let ctx = Ctx::authed(&app, &headers, &authed.csrf, &path);
            (status, log::page(&ctx, &rc, &tail)).into_response()
        }
        Reply::Fragment if replaces(after, &lines, next) => (
            [(HX_RETARGET, TILE_TARGET), (HX_RESWAP, OUTER_AT_ONCE)],
            Html(log::tile(&rc, &tail).into_string()),
        )
            .into_response(),
        Reply::Fragment => Html(log::appended(&rc, &tail).into_string()).into_response(),
    }
}

pub async fn inspect(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, account, view)): Path<(String, String, String)>,
    Query(query): Query<InspectQuery>,
    headers: HeaderMap,
) -> Response {
    let (Some(account), Some(view), Some(slot)) = (
        account_id(&account),
        View::parse(&view, &query.page),
        app.projects.get(&id),
    ) else {
        return not_found(&app, &headers);
    };
    let answer = match ask(&slot, authed.actor(), view.request(account)).await {
        Ok(ApiResponse::Inspect(text)) => Ok(text),
        Ok(ApiResponse::Error(error)) => Err(error),
        Ok(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(aborted) => return aborted.into_response(),
    };
    let shown = Shown {
        account,
        view,
        body: match &answer {
            Ok(text) => Body::Text(text),
            Err(error) => Body::Failed(error),
        },
    };
    let rc = RenderCtx::new(&authed.csrf, &slot.id);
    match Reply::of(&headers) {
        Reply::Page => {
            let status = answer
                .as_ref()
                .map_or_else(|error| status_of(error.kind), |_| StatusCode::OK);
            let path = view.url(&rc, account);
            let ctx = Ctx::authed(&app, &headers, &authed.csrf, &path);
            (status, preview::page(&ctx, &rc, &shown)).into_response()
        }
        Reply::Fragment => Html(preview::tile(&rc, &shown).into_string()).into_response(),
    }
}

pub async fn save(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, account)): Path<(String, String)>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let (Some(account), Some(slot)) = (account_id(&account), app.projects.get(&id)) else {
        return not_found(&app, &headers);
    };
    let place = Place::Account(account);
    let edits = edits(pairs);
    let worker = slot.clone();
    let actor = authed.actor();
    let answered = blocking(move || worker.override_account(&actor, account, edits)).await;
    answer(&app, &authed, &headers, &slot, place, answered).await
}

pub(super) fn edits(pairs: Vec<(String, String)>) -> Vec<OverrideEdit> {
    let mut posted: [Option<String>; KEYS] = Default::default();
    let mut shown: [Option<String>; KEYS] = Default::default();
    for (name, raw) in pairs {
        let (slots, name) = match name.strip_prefix(WAS_PREFIX) {
            Some(name) => (&mut shown, name),
            None => (&mut posted, name.as_str()),
        };
        if let Some(slot) = OverrideKey::from_name(name.as_bytes())
            .and_then(|key| OverrideKey::ALL.iter().position(|known| *known == key))
            .and_then(|at| slots.get_mut(at))
        {
            *slot = Some(raw);
        }
    }
    OverrideKey::ALL
        .iter()
        .zip(posted)
        .zip(shown)
        .filter_map(|((key, posted), shown)| {
            let posted = posted?;
            (!same(key.kind(), &posted, &shown?)).then(|| OverrideEdit {
                key: *key,
                value: Value::Text(posted.into_boxed_str()),
            })
        })
        .collect()
}

fn same(kind: Kind, posted: &str, shown: &str) -> bool {
    posted == shown
        || matches!((kind.parse(posted), kind.parse(shown)), (Ok(posted), Ok(shown)) if posted == shown)
}

fn replaces(after: u64, lines: &[LogLine], next: u64) -> bool {
    after == 0 || next < after || lines.first().is_some_and(|line| line.seq <= after)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/routes/account/tests.rs"]
mod tests;
