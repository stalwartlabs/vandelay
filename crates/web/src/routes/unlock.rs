/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::mem;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use axum::{Extension, Form};
use vandelay_migrate::flow::api::ApiError;
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::Level;
use zeroize::Zeroizing;

use crate::app::App;
use crate::projects::Unlocked;
use crate::render::block::Place;
use crate::render::{Ctx, step};
use crate::session::Authed;

use super::blocking;
use super::projects::not_found;
use super::tables::{HX_RESWAP, Here};
use super::wizard::{Reply, Settle, edits, note, refreshed, refusal, save, untick_first};

const NO_SWAP: &str = "none";

pub async fn unlock(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(mut pairs): Form<Vec<(String, String)>>,
) -> Response {
    let mut step = String::new();
    let mut passphrase = Zeroizing::new(String::new());
    let mut repeat = None;
    pairs.retain_mut(|(name, value)| {
        hashify::fnc_map!(name.as_bytes(),
            "step" => {
                step = mem::take(value);
                false
            },
            "passphrase" => {
                passphrase = Zeroizing::new(mem::take(value));
                false
            },
            "repeat" => {
                repeat = Some(Zeroizing::new(mem::take(value)));
                false
            },
            _ => true
        )
    });
    let (Some(slot), Some(place)) = (app.projects.get(&id), Place::parse(&step, None)) else {
        return not_found(&app, &headers);
    };
    let reply = Reply::of(&headers);
    let worker = slot.clone();
    let actor = authed.actor();
    match blocking(move || worker.unlock(&actor, passphrase, repeat)).await {
        Ok(Ok(unlocked)) => {
            let typed = edits(pairs);
            match (typed.is_empty(), unlocked) {
                (true, Unlocked::Opened) => return reply.redirect(&place.path(&slot.id)),
                (true, Unlocked::Already) => {
                    let notes = vec![note(Level::Info, Msg::UiAlreadyUnlocked, Box::default())];
                    return refreshed(&app, &authed, &headers, &slot, place, reply, notes).await;
                }
                (false, _) => {}
            }
            let here = Here {
                app: &app,
                authed: &authed,
                headers: &headers,
                reply,
            };
            match untick_first(here, &slot, place, &typed).await {
                Some(asking) => asking,
                None => save(&app, &authed, &headers, &slot, place, typed, Settle::Reload).await,
            }
        }
        Ok(Err(failed)) => {
            let refused = refusal(&ApiError::from(&failed), &slot);
            match reply {
                Reply::Page => {
                    refreshed(&app, &authed, &headers, &slot, place, reply, vec![refused]).await
                }
                Reply::Fragment => {
                    let path = place.path(&slot.id);
                    let ctx = Ctx::authed(&app, &headers, &authed.csrf, &path);
                    let notice = step::refused(&ctx, &slot.id, &refused);
                    ([(HX_RESWAP, NO_SWAP)], Html(notice.into_string())).into_response()
                }
            }
        }
        Err(aborted) => aborted.into_response(),
    }
}
