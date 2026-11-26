/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::thread;

use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::sync::mpsc;

use crate::app::App;
use crate::events::frame::Chunks;
use crate::events::streams::Reserved;
use crate::events::{BRIDGE_CAPACITY, Bridge, CHUNK_CAPACITY, Replay, Stream};
use crate::session::Authed;

use super::blocking;
use super::projects::not_found;

const LAST_EVENT_ID: &str = "last-event-id";
const EVENT_STREAM: &str = "text/event-stream";
const BRIDGE_THREAD: &str = "web-events";

pub async fn events(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(slot) = app.projects.get(&id) else {
        return not_found(&app, &headers);
    };
    let after = headers
        .get(LAST_EVENT_ID)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let Ok(Reserved { release, stop }) = app.streams.stream(&authed, &slot.id, slot.hold().into())
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let worker = slot.clone();
    let subscribed = blocking(move || (worker.subscribe(after), release)).await;
    let Ok((Some(subscription), release)) = subscribed else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let replay = Replay {
        after,
        upto: subscription.seq(),
    };
    app.streams.settle(&release);
    let bridge = Bridge {
        subscription,
        release,
    };
    let (tx, rx) = mpsc::channel(BRIDGE_CAPACITY);
    let bridged = thread::Builder::new()
        .name(BRIDGE_THREAD.into())
        .spawn(move || bridge.run(&tx));
    if bridged.is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let (out, chunks) = mpsc::channel(CHUNK_CAPACITY);
    let stream = Stream {
        app: app.clone(),
        authed,
        slot,
        replay,
        stop,
    };
    tokio::spawn(stream.run(rx, out));
    (
        [(CONTENT_TYPE, HeaderValue::from_static(EVENT_STREAM))],
        Body::from_stream(Chunks(chunks)),
    )
        .into_response()
}
