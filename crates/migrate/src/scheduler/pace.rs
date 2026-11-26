/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use time::{Duration, OffsetDateTime};
use vandelay_connect::model::Pacing;

use crate::jobs::AccountId;

const HOURS: usize = 24;
const WINDOW_HOURS: i64 = 24;
const HOUR_SECONDS: i64 = 3600;
pub(super) const PACE_WINDOW: Duration = Duration::hours(WINDOW_HOURS);
pub const PACE_THRESHOLD_PERCENT: u64 = 90;
const PERCENT: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaceWindow {
    buckets: [u64; HOURS],
    newest: i64,
}

impl PaceWindow {
    pub fn new(now: OffsetDateTime) -> PaceWindow {
        PaceWindow {
            buckets: [0; HOURS],
            newest: PaceWindow::hour(now),
        }
    }

    fn hour(at: OffsetDateTime) -> i64 {
        at.unix_timestamp().div_euclid(HOUR_SECONDS)
    }

    fn advance(&mut self, now: OffsetDateTime) {
        let hour = PaceWindow::hour(now);
        let Some(elapsed) = usize::try_from(hour - self.newest)
            .ok()
            .filter(|elapsed| *elapsed > 0)
        else {
            return;
        };
        if elapsed >= HOURS {
            self.buckets = [0; HOURS];
        } else {
            self.buckets.rotate_left(elapsed);
            if let Some(fresh) = self.buckets.get_mut(HOURS - elapsed..) {
                fresh.fill(0);
            }
        }
        self.newest = hour;
    }

    pub fn record(&mut self, now: OffsetDateTime, bytes: u64) {
        self.advance(now);
        if let Some(current) = self.buckets.last_mut() {
            *current = current.saturating_add(bytes);
        }
    }

    pub fn total(&mut self, now: OffsetDateTime) -> u64 {
        self.advance(now);
        self.buckets
            .iter()
            .fold(0u64, |sum, bytes| sum.saturating_add(*bytes))
    }

    pub fn suspend_until(&mut self, now: OffsetDateTime, cap: u64) -> Option<OffsetDateTime> {
        let threshold = (cap / PERCENT * PACE_THRESHOLD_PERCENT
            + cap % PERCENT * PACE_THRESHOLD_PERCENT / PERCENT)
            .max(1);
        let mut total = self.total(now);
        if total < threshold {
            return None;
        }
        let oldest = self.newest - (WINDOW_HOURS - 1);
        (oldest..)
            .zip(self.buckets)
            .find_map(|(hour, bytes)| {
                total = total.saturating_sub(bytes);
                (total < threshold).then_some(hour)
            })
            .and_then(|hour| {
                OffsetDateTime::from_unix_timestamp((hour + WINDOW_HOURS) * HOUR_SECONDS).ok()
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Paced {
    window: PaceWindow,
    seen: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Pacer {
    cap: Option<u64>,
    accounts: HashMap<AccountId, Paced>,
}

impl Pacer {
    pub fn new(pacing: Pacing) -> Pacer {
        Pacer {
            cap: match pacing {
                Pacing::Unlimited => None,
                Pacing::DailyBytes(cap) => Some(cap),
            },
            accounts: HashMap::new(),
        }
    }

    pub const fn paced(&self) -> bool {
        self.cap.is_some()
    }

    fn paced_mut(&mut self, account: AccountId, now: OffsetDateTime) -> &mut Paced {
        self.accounts.entry(account).or_insert_with(|| Paced {
            window: PaceWindow::new(now),
            seen: 0,
        })
    }

    pub fn restore(&mut self, history: impl IntoIterator<Item = (AccountId, OffsetDateTime, u64)>) {
        if self.cap.is_none() {
            return;
        }
        for (account, at, bytes) in history {
            self.paced_mut(account, at).window.record(at, bytes);
        }
    }

    pub fn started(&mut self, account: AccountId, now: OffsetDateTime) {
        if self.cap.is_some() {
            self.paced_mut(account, now).seen = 0;
        }
    }

    pub fn sample(
        &mut self,
        account: AccountId,
        task_bytes: u64,
        now: OffsetDateTime,
    ) -> Option<OffsetDateTime> {
        let cap = self.cap?;
        let paced = self.paced_mut(account, now);
        let fresh = task_bytes.saturating_sub(paced.seen);
        paced.seen = paced.seen.max(task_bytes);
        paced.window.record(now, fresh);
        paced.window.suspend_until(now, cap)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/pace/tests.rs"]
mod tests;
