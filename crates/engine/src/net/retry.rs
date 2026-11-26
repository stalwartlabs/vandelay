/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::process;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use time::format_description::BorrowedFormatItem;
use time::macros::format_description;
use time::parsing::Parsed;
use time::{OffsetDateTime, PrimitiveDateTime};
use ureq::config::ConfigBuilder;
use ureq::typestate::AgentScope;

use crate::sync::cancel::{Cancel, Cancelled};

const IO_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_BASE: Duration = Duration::from_millis(500);
const DEFAULT_CAP: Duration = Duration::from_secs(30);
pub const THROTTLE_BASE: Duration = Duration::from_secs(1);
const THROTTLE_LEVEL_CAP: u32 = 16;
const BACKOFF_SHIFT_CAP: u32 = 32;
const THROTTLE_SHIFT_CAP: u32 = 20;
const SEED_FALLBACK: u64 = 0x9E37_79B9_7F4A_7C15;
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(600);

pub const IMF_FIXDATE: &[BorrowedFormatItem<'static>] = format_description!(
    "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
);
const RFC850_DATE: &[BorrowedFormatItem<'static>] = format_description!(
    "[weekday], [day]-[month repr:short]-[year repr:last_two] [hour]:[minute]:[second] GMT"
);
const ASCTIME_DATE: &[BorrowedFormatItem<'static>] = format_description!(
    "[weekday repr:short] [month repr:short] [day padding:space] [hour]:[minute]:[second] [year]"
);
const RFC850_FUTURE_YEARS: i32 = 50;
const LEAP_YEAR_PROBE: i32 = 2000;

const TOO_MANY_REQUESTS: u16 = 429;
const BAD_GATEWAY: u16 = 502;
const SERVICE_UNAVAILABLE: u16 = 503;
const GATEWAY_TIMEOUT: u16 = 504;

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base: Duration,
    pub cap: Duration,
    pub io_timeout: Duration,
}

impl RetryPolicy {
    pub fn new(max_retries: u32) -> Self {
        RetryPolicy {
            max_retries,
            base: DEFAULT_BASE,
            cap: DEFAULT_CAP,
            io_timeout: IO_TIMEOUT,
        }
    }

    pub fn apply_timeouts(&self, builder: ConfigBuilder<AgentScope>) -> ConfigBuilder<AgentScope> {
        let timeout = Some(self.io_timeout);
        builder
            .timeout_connect(timeout)
            .timeout_per_read(timeout)
            .timeout_per_write(timeout)
    }

    pub fn backoff(&self, attempt: u32, jitter: &Jitter) -> Duration {
        let shift = attempt.saturating_sub(1).min(BACKOFF_SHIFT_CAP);
        let scaled = self
            .base
            .saturating_mul(1u32.checked_shl(shift).unwrap_or(u32::MAX));
        jitter.uniform(scaled.min(self.cap))
    }

    pub fn throttle_backoff(&self, level: u32, jitter: &Jitter) -> Duration {
        let shift = level.saturating_sub(1).min(THROTTLE_SHIFT_CAP);
        let scaled = THROTTLE_BASE
            .saturating_mul(1u32.checked_shl(shift).unwrap_or(u32::MAX))
            .min(self.cap);
        let half = scaled / 2;
        half + jitter.uniform(scaled - half)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Retry,
    Fatal,
}

impl Disposition {
    pub fn of_status(status: u16) -> Disposition {
        match status {
            TOO_MANY_REQUESTS | BAD_GATEWAY | SERVICE_UNAVAILABLE | GATEWAY_TIMEOUT => {
                Disposition::Retry
            }
            _ => Disposition::Fatal,
        }
    }
}

#[derive(Debug)]
pub struct Jitter(AtomicU64);

impl Jitter {
    pub fn new() -> Jitter {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(SEED_FALLBACK);
        Jitter::with_seed(nanos ^ u64::from(process::id()).rotate_left(32))
    }

    pub fn with_seed(seed: u64) -> Jitter {
        Jitter(AtomicU64::new(seed.max(1)))
    }

    pub fn next_u64(&self) -> u64 {
        let mut current = self.0.load(Ordering::Relaxed);
        loop {
            let next = Jitter::step(current);
            match self
                .0
                .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return next,
                Err(seen) => current = seen,
            }
        }
    }

    fn step(mut x: u64) -> u64 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    }

    pub fn uniform(&self, span: Duration) -> Duration {
        let nanos = span.as_nanos();
        if nanos == 0 {
            return Duration::ZERO;
        }
        let pick = u128::from(self.next_u64()) % (nanos + 1);
        Duration::from_nanos(u64::try_from(pick).unwrap_or(u64::MAX))
    }
}

impl Default for Jitter {
    fn default() -> Jitter {
        Jitter::new()
    }
}

#[derive(Debug, Default)]
pub struct Cooldown {
    until: Mutex<Option<Instant>>,
}

impl Cooldown {
    pub fn new() -> Cooldown {
        Cooldown::default()
    }

    pub fn arm(&self, delay: Duration) {
        let Some(target) = Instant::now().checked_add(delay) else {
            return;
        };
        if let Ok(mut guard) = self.until.lock()
            && guard.is_none_or(|current| target > current)
        {
            *guard = Some(target);
        }
    }

    pub fn remaining(&self) -> Option<Duration> {
        let until = (*self.until.lock().ok()?)?;
        until
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    pub fn wait(&self, cancel: &Cancel) -> Result<(), Cancelled> {
        while let Some(remaining) = self.remaining() {
            cancel.sleep(remaining)?;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct RateLimit {
    cooldown: Cooldown,
    level: AtomicU32,
}

impl RateLimit {
    pub fn new() -> RateLimit {
        RateLimit::default()
    }

    pub fn cooldown(&self) -> &Cooldown {
        &self.cooldown
    }

    pub fn level(&self) -> u32 {
        self.level.load(Ordering::Relaxed)
    }

    pub fn on_success(&self) {
        self.level.store(0, Ordering::Relaxed);
    }

    pub fn on_throttle(
        &self,
        policy: &RetryPolicy,
        jitter: &Jitter,
        retry_after: Option<Duration>,
    ) -> Duration {
        let level = self
            .level
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1)
            .min(THROTTLE_LEVEL_CAP);
        let delay =
            retry_after.map_or_else(|| policy.throttle_backoff(level, jitter), RetryAfter::clamp);
        self.cooldown.arm(delay);
        delay
    }
}

pub struct RetryAfter;

impl RetryAfter {
    pub fn parse(value: &str, now: SystemTime) -> Option<Duration> {
        let trimmed = value.trim();
        if let Ok(secs) = trimmed.parse::<u64>() {
            return Some(Duration::from_secs(secs));
        }
        let parsed = RetryAfter::http_date(trimmed, now)?;
        SystemTime::from(parsed.assume_utc())
            .duration_since(now)
            .ok()
    }

    fn http_date(value: &str, now: SystemTime) -> Option<PrimitiveDateTime> {
        PrimitiveDateTime::parse(value, IMF_FIXDATE)
            .or_else(|_| PrimitiveDateTime::parse(value, ASCTIME_DATE))
            .ok()
            .or_else(|| RetryAfter::rfc850_date(value, now))
    }

    fn rfc850_date(value: &str, now: SystemTime) -> Option<PrimitiveDateTime> {
        let mut parsed = Parsed::new();
        let rest = parsed.parse_items(value.as_bytes(), RFC850_DATE).ok()?;
        if !rest.is_empty() {
            return None;
        }
        let now = OffsetDateTime::from(now);
        let limit = (
            now.year() + RFC850_FUTURE_YEARS,
            u8::from(now.month()),
            now.day(),
            now.time(),
        );
        let probe = PrimitiveDateTime::try_from(parsed.with_year(LEAP_YEAR_PROBE)?).ok()?;
        let base = now.year() - now.year().rem_euclid(100) + i32::from(parsed.year_last_two()?);
        let year = [base + 100, base, base - 100]
            .into_iter()
            .find(|&year| (year, u8::from(probe.month()), probe.day(), probe.time()) <= limit)?;
        PrimitiveDateTime::try_from(parsed.with_year(year)?).ok()
    }

    pub fn clamp(delay: Duration) -> Duration {
        delay.min(MAX_RETRY_AFTER)
    }

    pub fn parse_now(value: &str) -> Option<Duration> {
        RetryAfter::parse(value, SystemTime::now())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryWait(pub Duration);

impl fmt::Display for RetryWait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let total = self.0.as_secs();
        match total {
            0 => write!(f, "{}ms", self.0.as_millis()),
            1..60 => write!(f, "{total}s"),
            60..3600 => write!(f, "{}m{:02}s", total / 60, total % 60),
            _ => write!(
                f,
                "{}h{:02}m{:02}s",
                total / 3600,
                (total % 3600) / 60,
                total % 60
            ),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/retry/tests.rs"]
mod tests;
