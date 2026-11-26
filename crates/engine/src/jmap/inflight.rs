/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::net::budget::Slots;
use crate::sync::cancel::{Cancel, Cancelled};

pub struct Semaphore {
    slots: Slots,
}

impl Semaphore {
    pub fn new(capacity: u64) -> Semaphore {
        Semaphore {
            slots: Slots::new(capacity),
        }
    }

    pub fn acquire(&self, cancel: &Cancel) -> Result<Permit<'_>, Cancelled> {
        self.slots.acquire(cancel)?;
        Ok(Permit { slots: &self.slots })
    }
}

pub struct Permit<'a> {
    slots: &'a Slots,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.slots.release();
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/jmap/inflight/tests.rs"]
mod tests;
