/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::num::NonZeroU16;
use std::time::Duration;

use time::OffsetDateTime;

use crate::jobs::AccountId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaRecord {
    pub account: AccountId,
    pub last_delta: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CutoverCheck {
    pub stale: Vec<DeltaRecord>,
    pub blocking: Vec<AccountId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaStatus {
    Fresh,
    Stale,
    Blocking,
}

impl DeltaRecord {
    pub fn status(self, now: OffsetDateTime, max_delta_age: Duration) -> DeltaStatus {
        match self.last_delta {
            None => DeltaStatus::Blocking,
            Some(at) if now - at > max_delta_age => DeltaStatus::Stale,
            Some(_) => DeltaStatus::Fresh,
        }
    }

    pub fn sweep_order(records: &mut [DeltaRecord]) {
        records.sort_unstable_by_key(|record| (record.last_delta, record.account));
    }
}

impl CutoverCheck {
    pub fn of(records: &[DeltaRecord], now: OffsetDateTime, max_delta_age: Duration) -> Self {
        let mut check = CutoverCheck::default();
        for record in records {
            match record.status(now, max_delta_age) {
                DeltaStatus::Blocking => check.blocking.push(record.account),
                DeltaStatus::Stale => check.stale.push(*record),
                DeltaStatus::Fresh => {}
            }
        }
        check
    }

    pub fn confirmable(&self) -> bool {
        self.blocking.is_empty()
    }
}

pub fn sweep_estimate(
    accounts: usize,
    durations: &mut [Duration],
    parallel: NonZeroU16,
) -> Duration {
    if durations.is_empty() {
        return Duration::ZERO;
    }
    let middle = durations.len() / 2;
    let (_, median, _) = durations.select_nth_unstable(middle);
    median.saturating_mul(u32::try_from(accounts).unwrap_or(u32::MAX)) / u32::from(parallel.get())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/sweep/tests.rs"]
mod tests;
