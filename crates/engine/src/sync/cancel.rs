/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::Duration;

use crate::error::Error;

pub const CANCEL_POLL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum CancelLevel {
    Run = 0,
    Drain = 1,
    Abort = 2,
}

impl CancelLevel {
    const fn from_raw(raw: u8) -> CancelLevel {
        match raw {
            0 => CancelLevel::Run,
            1 => CancelLevel::Drain,
            _ => CancelLevel::Abort,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("interrupted")]
pub struct Cancelled;

impl From<Cancelled> for Error {
    fn from(_: Cancelled) -> Error {
        Error::Cancelled
    }
}

#[derive(Debug, Clone, Default)]
pub struct Cancel {
    own: Arc<AtomicU8>,
    parent: Option<Arc<AtomicU8>>,
}

impl Cancel {
    pub fn child(&self) -> Cancel {
        Cancel {
            own: Arc::default(),
            parent: Some(self.parent.as_ref().unwrap_or(&self.own).clone()),
        }
    }

    pub fn level(&self) -> CancelLevel {
        let own = self.own.load(Ordering::Relaxed);
        let parent = self
            .parent
            .as_ref()
            .map_or(0, |parent| parent.load(Ordering::Relaxed));
        CancelLevel::from_raw(own.max(parent))
    }

    pub fn is_running(&self) -> bool {
        self.level() == CancelLevel::Run
    }

    pub fn drain(&self) {
        self.raise(CancelLevel::Drain);
    }

    pub fn abort(&self) {
        self.raise(CancelLevel::Abort);
    }

    pub fn check(&self) -> Result<(), Error> {
        Ok(self.poll()?)
    }

    pub fn poll(&self) -> Result<(), Cancelled> {
        if self.is_running() {
            Ok(())
        } else {
            Err(Cancelled)
        }
    }

    pub fn sleep(&self, duration: Duration) -> Result<(), Cancelled> {
        let mut left = duration;
        while !left.is_zero() {
            self.poll()?;
            let step = left.min(CANCEL_POLL);
            thread::sleep(step);
            left -= step;
        }
        self.poll()
    }

    fn raise(&self, level: CancelLevel) {
        self.own.fetch_max(level as u8, Ordering::Relaxed);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/cancel/tests.rs"]
mod tests;
