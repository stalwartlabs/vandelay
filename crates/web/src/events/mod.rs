/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod coalesce;
pub mod frame;
pub mod streams;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use crossbeam_channel::RecvTimeoutError;
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval, sleep_until, timeout};
use vandelay_migrate::flow::event::{ApiEvent, ProgressView, PromptKind};
use vandelay_migrate::flow::pending::Totals;
use vandelay_migrate::jobs::AccountId;
use vandelay_migrate::runner::Subscription;

use crate::app::App;
use crate::projects::Slot;
use crate::render::RenderCtx;
use crate::render::prompt::{
    self, ALERT_EVENT, CHANGED_EVENT, DomId, END_EVENT, JOB_EVENT, LIVE_EVENT, PROMPT_EVENT,
    RESYNC_EVENT, STOPPED_EVENT,
};
use crate::session::Authed;

use self::coalesce::Coalescer;
use self::frame::{Frames, KEEPALIVE};
use self::streams::{Release, Stop, Stopped};

pub const PROGRESS_WINDOW: Duration = Duration::from_millis(500);
pub const LIVE_WINDOW: Duration = Duration::from_secs(10);
pub const CHANGED_WINDOW: Duration = Duration::from_secs(2);
pub const TICK: Duration = Duration::from_secs(5);
pub const SEND_DEADLINE: Duration = TICK;
pub const BRIDGE_POLL: Duration = Duration::from_millis(100);
pub const BRIDGE_CAPACITY: usize = 256;
pub const CHUNK_CAPACITY: usize = 16;
const CLOSED_DATA: &str = "closed";

pub const fn forwarded(event: &ApiEvent) -> bool {
    matches!(
        event,
        ApiEvent::Prompt { .. }
            | ApiEvent::Account { .. }
            | ApiEvent::PromptClosed { .. }
            | ApiEvent::Alert { .. }
            | ApiEvent::Progress { .. }
            | ApiEvent::Totals { .. }
            | ApiEvent::Resync { .. }
            | ApiEvent::PreflightDone { .. }
            | ApiEvent::Finished { id: None, .. }
    )
}

#[derive(Debug)]
pub struct Bridge {
    pub subscription: Subscription,
    pub release: Release,
}

impl Bridge {
    pub fn run(self, tx: &mpsc::Sender<ApiEvent>) {
        forward(&self.subscription, tx);
    }
}

fn forward(subscription: &Subscription, tx: &mpsc::Sender<ApiEvent>) {
    loop {
        match subscription.events().recv_timeout(BRIDGE_POLL) {
            Ok(event) if forwarded(&event) => {
                if tx.blocking_send(event).is_err() {
                    return;
                }
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) if tx.is_closed() => return,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replay {
    pub after: Option<u64>,
    pub upto: u64,
}

#[derive(Debug)]
pub struct Stream {
    pub app: Arc<App>,
    pub authed: Authed,
    pub slot: Arc<Slot>,
    pub replay: Replay,
    pub stop: Stop,
}

impl Stream {
    pub async fn run(self, mut events: mpsc::Receiver<ApiEvent>, out: mpsc::Sender<Bytes>) {
        let Stream {
            app,
            authed,
            slot,
            replay,
            mut stop,
        } = self;
        let rc = RenderCtx::new(&authed.csrf, &slot.id);
        let mut closing = app.closing.subscribe();
        let mut progress: Coalescer<AccountId, (u64, ProgressView)> =
            Coalescer::new(PROGRESS_WINDOW);
        let mut live: Coalescer<(), (u64, Totals)> = Coalescer::new(LIVE_WINDOW);
        let mut changed: Coalescer<(), u64> = Coalescer::new(CHANGED_WINDOW);
        let mut frames = Frames::default();
        let mut skip = replay.after.unwrap_or(0);
        let mut tick = interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tick.tick().await;
        let mut stopped = false;
        loop {
            let next = progress
                .next()
                .into_iter()
                .chain(live.next())
                .chain(changed.next())
                .min();
            let wake = tokio::time::Instant::from_std(next.unwrap_or_else(Instant::now));
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else {
                        stopped = true;
                        break;
                    };
                    let now = Instant::now();
                    match event {
                        ApiEvent::Prompt { seq, prompt } if seq > skip => {
                            let plan = match prompt.kind {
                                PromptKind::Secret { .. } => {
                                    let worker = slot.clone();
                                    tokio::task::spawn_blocking(move || worker.shown_plan())
                                        .await
                                        .ok()
                                        .flatten()
                                }
                                PromptKind::DeviceCode { .. } | PromptKind::Unlock => None,
                            };
                            let shown = prompt::prompt(&rc, &prompt, plan.as_ref());
                            frames.push(Some(seq), PROMPT_EVENT, &shown.into_string());
                        }
                        ApiEvent::Prompt { .. } => {}
                        ApiEvent::PromptClosed { seq, id } => {
                            frames.push(Some(seq), DomId::Closed(id), CLOSED_DATA);
                        }
                        ApiEvent::Alert { seq, account, alert } => {
                            let shown = prompt::alert(&rc, account, &alert);
                            frames.push(Some(seq), ALERT_EVENT, &shown.into_string());
                        }
                        ApiEvent::Progress { seq, id, progress: view } => {
                            if let Some(item) = progress.offer(id, (seq, view), now) {
                                frames.push_progress(&rc, id, item);
                            }
                        }
                        ApiEvent::Totals { seq, totals } => {
                            if let Some(item) = live.offer((), (seq, *totals), now) {
                                frames.push_live(&rc, item);
                            }
                        }
                        ApiEvent::Resync { seq } => {
                            skip = replay.upto;
                            frames.push(Some(seq), RESYNC_EVENT, RESYNC_EVENT);
                        }
                        ApiEvent::PreflightDone { seq, .. }
                        | ApiEvent::Finished { seq, id: None, .. } => {
                            frames.push(Some(seq), JOB_EVENT, JOB_EVENT);
                        }
                        ApiEvent::Account { seq, .. } => {
                            if let Some(seq) = changed.offer((), seq, now) {
                                frames.push_changed(seq);
                            }
                        }
                        ApiEvent::Finished { .. }
                        | ApiEvent::Log { .. }
                        | ApiEvent::Runner { .. } => {}
                    }
                }
                () = sleep_until(wake), if next.is_some() => {
                    let now = Instant::now();
                    progress.due(now, |id, item| frames.push_progress(&rc, id, item));
                    live.due(now, |(), item| frames.push_live(&rc, item));
                    changed.due(now, |(), seq| frames.push_changed(seq));
                }
                _ = tick.tick() => {
                    if !app.sessions.alive(&authed, Instant::now()) {
                        break;
                    }
                    if frames.is_empty() && !deliver(&out, Bytes::from_static(KEEPALIVE)).await {
                        return;
                    }
                }
                () = async {
                    let _ = closing.wait_for(|closing| *closing).await;
                } => break,
                ended = stop.superseded() => {
                    stopped = ended == Stopped::Released;
                    break;
                }
                () = out.closed() => return,
            }
            if !frames.is_empty() && !deliver(&out, frames.take()).await {
                return;
            }
        }
        progress.drain(|id, item| frames.push_progress(&rc, id, item));
        live.drain(|(), item| frames.push_live(&rc, item));
        changed.drain(|(), seq| frames.push_changed(seq));
        if stopped {
            frames.push(None, STOPPED_EVENT, STOPPED_EVENT);
        }
        frames.push(None, END_EVENT, END_EVENT);
        deliver(&out, frames.take()).await;
    }
}

async fn deliver(out: &mpsc::Sender<Bytes>, chunk: Bytes) -> bool {
    matches!(timeout(SEND_DEADLINE, out.send(chunk)).await, Ok(Ok(())))
}

impl Frames {
    fn push_progress(
        &mut self,
        rc: &RenderCtx<'_>,
        account: AccountId,
        (seq, view): (u64, ProgressView),
    ) {
        let shown = prompt::progress(rc, &view);
        self.push(Some(seq), DomId::Progress(account), &shown.into_string());
    }

    fn push_changed(&mut self, seq: u64) {
        self.push(Some(seq), CHANGED_EVENT, CHANGED_EVENT);
    }

    fn push_live(&mut self, rc: &RenderCtx<'_>, (seq, totals): (u64, Totals)) {
        self.push(
            Some(seq),
            LIVE_EVENT,
            &prompt::live(rc, &totals).into_string(),
        );
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/events/tests.rs"]
mod tests;
