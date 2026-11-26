/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{Sender, bounded};
use rusqlite::Connection;
use vandelay_engine::inspect::{INSPECT_CAPACITY, InspectPage, InspectRequest, Page};
use vandelay_engine::logging::Styled;

use crate::flow::api::{AccountRef, ApiError, ApiErrorKind, Response};
use crate::flow::msg::Msg;
use crate::flow::table::PageRef;
use crate::flow::wire::ObjectKey;
use crate::jobs::AccountId;
use crate::project::ProjectDir;
use crate::state::archives;

use super::super::attempt::TapSender;
use super::Dispatcher;

pub(super) const TAP_WAIT: Duration = Duration::from_secs(5);
const INSPECT_THREAD: &str = "inspect";
const BUSY: &str = "the account's archive is busy; retry";
const PANICKED: &str = "the archive preview stopped unexpectedly";
const NO_ARCHIVE: &str = "has no archive yet";
const RETIRED: &str =
    "has no archive any more: Finish deleted the local archives of the completed accounts";
const MAX_OFFSET: u64 = i64::MAX.cast_unsigned();

pub(crate) struct InspectJob {
    request: InspectRequest,
    route: Route,
}

enum Route {
    Open(PathBuf),
    Tap(TapSender),
}

struct Inflight(Arc<AtomicUsize>);

impl Inflight {
    fn enter(count: &Arc<AtomicUsize>) -> Option<Inflight> {
        if count.load(Ordering::Acquire) >= INSPECT_CAPACITY {
            return None;
        }
        count.fetch_add(1, Ordering::AcqRel);
        Some(Inflight(Arc::clone(count)))
    }
}

impl Drop for Inflight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Dispatcher {
    pub(super) fn inspect(
        &self,
        account: &AccountRef,
        target: Option<ObjectKey>,
        page: PageRef,
        reply: Sender<Response>,
    ) {
        let job = match self.inspect_job(account, target, page) {
            Ok(job) => job,
            Err(response) => {
                let _ = reply.send(response);
                return;
            }
        };
        let Some(slot) = Inflight::enter(&self.inspecting) else {
            let _ = reply.send(Response::inspect_busy());
            return;
        };
        let fallback = reply.clone();
        let spawned = thread::Builder::new()
            .name(INSPECT_THREAD.into())
            .spawn(move || {
                let _slot = slot;
                let answer = catch_unwind(AssertUnwindSafe(|| job.answer()))
                    .unwrap_or_else(|_| Response::inspect_panicked());
                let _ = reply.send(answer);
            });
        if spawned.is_err() {
            let _ = fallback.send(Response::inspect_busy());
        }
    }

    fn inspect_job(
        &self,
        account: &AccountRef,
        target: Option<ObjectKey>,
        page: PageRef,
    ) -> Result<InspectJob, Response> {
        let (id, archive) = InspectJob::archive(&self.reader, &self.dir, account)?;
        let route = match self.attempts.holder(id) {
            None => Route::Open(archive),
            Some(Some(tap)) => Route::Tap(tap.clone()),
            Some(None) => return Err(Response::inspect_busy()),
        };
        Ok(InspectJob::new(target, page, route))
    }
}

impl InspectJob {
    pub(crate) fn read_only(
        reader: &Connection,
        dir: &ProjectDir,
        account: &AccountRef,
        target: Option<ObjectKey>,
        page: PageRef,
    ) -> Response {
        match InspectJob::archive(reader, dir, account) {
            Ok((_, archive)) => {
                let job = InspectJob::new(target, page, Route::Open(archive));
                catch_unwind(AssertUnwindSafe(|| job.answer()))
                    .unwrap_or_else(|_| Response::inspect_panicked())
            }
            Err(response) => response,
        }
    }

    fn archive(
        reader: &Connection,
        dir: &ProjectDir,
        account: &AccountRef,
    ) -> Result<(AccountId, PathBuf), Response> {
        let id = account
            .resolve(reader)
            .map_err(|error| Response::from(ApiError::from(&error)))?;
        let archive = archives::existing(reader, dir, id)
            .map_err(|error| Response::project_error(&error))?
            .filter(|path| path.exists());
        let Some(archive) = archive else {
            let retired =
                archives::retired(reader, id).map_err(|error| Response::project_error(&error))?;
            let text = if retired { RETIRED } else { NO_ARCHIVE };
            return Err(Response::error(
                ApiErrorKind::NotFound,
                Msg::ErrorEngine,
                Some(&format_args!("account {id} {text}")),
            ));
        };
        Ok((id, archive))
    }

    fn new(target: Option<ObjectKey>, page: PageRef, route: Route) -> InspectJob {
        let page = page.clamped();
        InspectJob {
            request: InspectRequest {
                target: target.map(|key| key.0),
                page: Page {
                    limit: Some(usize::from(page.size)),
                    offset: usize::try_from(page.offset.min(MAX_OFFSET)).unwrap_or(usize::MAX),
                },
                styled: Styled::Plain,
            },
            route,
        }
    }

    pub(super) fn answer(&self) -> Response {
        let page = match &self.route {
            Route::Open(archive) => Some(self.request.render(archive)),
            Route::Tap(tap) => self.through(tap),
        };
        match page {
            Some(Ok(bytes)) => Response::Inspect(
                String::from_utf8(bytes)
                    .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
                    .into_boxed_str(),
            ),
            Some(Err(error)) if !error.is_busy() => Response::from(ApiError::from(&error)),
            Some(Err(_)) | None => Response::inspect_busy(),
        }
    }

    fn through(&self, tap: &TapSender) -> Option<InspectPage> {
        let (reply, page) = bounded(1);
        tap.try_send((self.request, reply)).ok()?;
        page.recv_timeout(TAP_WAIT).ok()
    }
}

impl Response {
    #[cold]
    fn inspect_panicked() -> Response {
        Response::error(ApiErrorKind::Internal, Msg::ErrorEngine, Some(&PANICKED))
    }

    fn inspect_busy() -> Response {
        Response::error(ApiErrorKind::Busy, Msg::ErrorEngine, Some(&BUSY))
    }
}
