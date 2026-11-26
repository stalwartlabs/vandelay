/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use serde::{Deserialize, Serialize};

use crate::sync::{RunOutcome, SUMMARY_TYPES, SummaryType, TypeCounts};

pub const EVENT_CAPACITY: usize = 4096;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const NEVER: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunTag {
    pub account: u32,
    pub run: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Info,
    Progress,
    Note,
    Notice,
    Warn,
    Error,
    Wire,
}

impl LogLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            LogLevel::Info => "info",
            LogLevel::Progress => "progress",
            LogLevel::Note => "note",
            LogLevel::Notice => "notice",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
            LogLevel::Wire => "wire",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Connecting,
    Enumerating,
    Fetching,
    Committing,
    Matching,
    Uploading,
    Pruning,
    Done,
}

impl Phase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Phase::Connecting => "connecting",
            Phase::Enumerating => "enumerating",
            Phase::Fetching => "fetching",
            Phase::Committing => "committing",
            Phase::Matching => "matching",
            Phase::Uploading => "uploading",
            Phase::Pruning => "pruning",
            Phase::Done => "done",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthPrompt {
    DeviceCode {
        url: Box<str>,
        code: Box<str>,
        expires_in: Duration,
        message: Option<Box<str>>,
    },
}

impl fmt::Display for AuthPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthPrompt::DeviceCode {
                message: Some(message),
                ..
            } => f.write_str(message),
            AuthPrompt::DeviceCode { url, code, .. } => {
                write!(f, "To sign in, open {url} and enter the code {code}")
            }
        }
    }
}

#[derive(Debug)]
pub enum Event {
    Log {
        tag: RunTag,
        level: LogLevel,
        text: Box<str>,
    },
    Phase {
        tag: RunTag,
        ty: SummaryType,
        phase: Phase,
    },
    Progress {
        tag: RunTag,
        ty: SummaryType,
        done: u64,
        total: Option<u64>,
        bytes: u64,
    },
    Counts {
        tag: RunTag,
        ty: SummaryType,
        counts: Box<TypeCounts>,
    },
    Prompt {
        tag: RunTag,
        prompt: Box<AuthPrompt>,
    },
    PromptDone {
        tag: RunTag,
    },
    Throttled {
        tag: RunTag,
        host: Box<str>,
        wait: Duration,
    },
    Finished {
        tag: RunTag,
        outcome: Box<RunOutcome>,
    },
}

const _: () = assert!(size_of::<Event>() <= 48);

#[derive(Debug, Clone)]
pub struct EventTx {
    tx: Sender<Event>,
    run: RunTag,
    shared: Arc<TxShared>,
}

#[derive(Debug)]
struct TxShared {
    start: Instant,
    last_progress: [AtomicU64; SUMMARY_TYPES],
    tallies: [Tally; SUMMARY_TYPES],
    dropped: AtomicU64,
}

#[derive(Debug)]
struct Tally {
    done: AtomicU64,
    bytes: AtomicU64,
    total: AtomicU64,
}

impl Tally {
    const fn new() -> Tally {
        Tally {
            done: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            total: AtomicU64::new(NEVER),
        }
    }

    fn total(&self) -> Option<u64> {
        let total = self.total.load(Ordering::Relaxed);
        (total != NEVER).then_some(total)
    }
}

impl EventTx {
    pub fn channel(run: RunTag) -> (EventTx, Receiver<Event>) {
        let (tx, rx) = bounded(EVENT_CAPACITY);
        (EventTx::new(tx, run), rx)
    }

    pub fn new(tx: Sender<Event>, run: RunTag) -> EventTx {
        EventTx {
            tx,
            run,
            shared: Arc::new(TxShared {
                start: Instant::now(),
                last_progress: [const { AtomicU64::new(NEVER) }; SUMMARY_TYPES],
                tallies: [const { Tally::new() }; SUMMARY_TYPES],
                dropped: AtomicU64::new(0),
            }),
        }
    }

    pub fn tag(&self) -> RunTag {
        self.run
    }

    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    pub(super) fn log(&self, level: LogLevel, text: Box<str>) {
        self.offer(Event::Log {
            tag: self.run,
            level,
            text,
        });
    }

    pub(super) fn progress(&self, ty: SummaryType, done: u64, total: Option<u64>, bytes: u64) {
        let before = self
            .shared
            .tallies
            .get(ty.index())
            .map_or(0, |tally| tally.done.swap(done, Ordering::Relaxed));
        let event = Event::Progress {
            tag: self.run,
            ty,
            done,
            total,
            bytes,
        };
        if total.is_some_and(|total| done >= total && (before < total || done < before)) {
            self.send(event);
        } else if self.progress_due(ty) {
            self.offer(event);
        }
    }

    pub(super) fn progress_start(&self, ty: SummaryType, total: Option<u64>) {
        if let Some(tally) = self.shared.tallies.get(ty.index()) {
            tally.done.store(0, Ordering::Relaxed);
            tally.bytes.store(0, Ordering::Relaxed);
            tally.total.store(total.unwrap_or(NEVER), Ordering::Relaxed);
        }
        self.send(Event::Progress {
            tag: self.run,
            ty,
            done: 0,
            total,
            bytes: 0,
        });
    }

    pub(super) fn progress_add(&self, ty: SummaryType, items: u64, bytes: u64) {
        let Some(tally) = self.shared.tallies.get(ty.index()) else {
            return;
        };
        let before = tally.done.fetch_add(items, Ordering::Relaxed);
        let done = before.saturating_add(items);
        let bytes = tally
            .bytes
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        let total = tally.total();
        let event = Event::Progress {
            tag: self.run,
            ty,
            done,
            total,
            bytes,
        };
        if total.is_some_and(|total| before < total && done >= total) {
            self.send(event);
        } else if self.progress_due(ty) {
            self.offer(event);
        }
    }

    pub(super) fn throttled(&self, host: &str, wait: Duration) {
        self.offer(Event::Throttled {
            tag: self.run,
            host: host.into(),
            wait,
        });
    }

    pub(super) fn send(&self, event: Event) {
        let _ = self.tx.send(event);
    }

    fn progress_due(&self, ty: SummaryType) -> bool {
        let Some(slot) = self.shared.last_progress.get(ty.index()) else {
            return true;
        };
        let now = u64::try_from(self.shared.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let interval = u64::try_from(PROGRESS_INTERVAL.as_millis()).unwrap_or(u64::MAX);
        let last = slot.load(Ordering::Relaxed);
        if last != NEVER && now.saturating_sub(last) < interval {
            return false;
        }
        slot.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    fn offer(&self, event: Event) {
        if let Err(TrySendError::Full(_)) = self.tx.try_send(event) {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/logging/event/tests.rs"]
mod tests;
