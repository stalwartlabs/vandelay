/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crate::net::http::RetryStats;
use crate::net::retry::Jitter;
use crate::sync::cancel::{Cancel, Cancelled};

const SHARED_BASE: Duration = Duration::from_millis(1_000);
const TRANSPORT_BASE: Duration = Duration::from_millis(500);
const DELAY_CAP: Duration = Duration::from_millis(30_000);
const LEVEL_CAP: u32 = 16;
const SHIFT_CAP: u32 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    TransportDrop,
    Transient,
    Fatal,
}

pub trait Retryable {
    fn fault(&self) -> Fault;
}

#[derive(Debug)]
pub enum RetryError<E> {
    Exhausted { error: E, fault: Fault },
    Fatal(E),
    Reconnect(E),
}

impl<E> RetryError<E> {
    pub fn into_inner(self) -> E {
        match self {
            RetryError::Exhausted { error, .. }
            | RetryError::Fatal(error)
            | RetryError::Reconnect(error) => error,
        }
    }
}

#[derive(Clone)]
pub struct BackoffState {
    inner: Arc<BackoffInner>,
}

struct BackoffInner {
    level: AtomicU32,
    transient_retries: AtomicU32,
    transport_retries: AtomicU32,
    jitter: Jitter,
    cancel: Cancel,
}

impl BackoffState {
    pub fn new(cancel: &Cancel) -> BackoffState {
        BackoffState {
            inner: Arc::new(BackoffInner {
                level: AtomicU32::new(0),
                transient_retries: AtomicU32::new(0),
                transport_retries: AtomicU32::new(0),
                jitter: Jitter::default(),
                cancel: cancel.clone(),
            }),
        }
    }

    pub fn reset(&self) {
        self.inner.level.store(0, Ordering::Relaxed);
    }

    pub fn current_level(&self) -> u32 {
        self.inner.level.load(Ordering::Relaxed)
    }

    pub fn transient_retries(&self) -> u32 {
        self.inner.transient_retries.load(Ordering::Relaxed)
    }

    pub fn transport_retries(&self) -> u32 {
        self.inner.transport_retries.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> RetryStats {
        let transient = u64::from(self.transient_retries());
        RetryStats {
            retries_observed: transient + u64::from(self.transport_retries()),
            retry_after_sleeps: transient,
        }
    }

    pub fn next_shared_delay(&self) -> Duration {
        let prev = self.inner.level.fetch_add(1, Ordering::Relaxed);
        self.inner.transient_retries.fetch_add(1, Ordering::Relaxed);
        let scaled = BackoffState::scaled(SHARED_BASE, prev.saturating_add(1));
        let half = scaled / 2;
        half + self.inner.jitter.uniform(scaled - half)
    }

    pub fn transport_delay(&self, attempt: u32) -> Duration {
        self.inner.transport_retries.fetch_add(1, Ordering::Relaxed);
        self.inner
            .jitter
            .uniform(BackoffState::scaled(TRANSPORT_BASE, attempt))
    }

    fn scaled(base: Duration, level: u32) -> Duration {
        let shift = level.min(LEVEL_CAP).saturating_sub(1).min(SHIFT_CAP);
        base.saturating_mul(1 << shift).min(DELAY_CAP)
    }

    pub fn run<C: ?Sized, T, E: Retryable + From<Cancelled>>(
        &self,
        max_retries: u32,
        target: &mut C,
        mut op: impl FnMut(&mut C) -> Result<T, E>,
        mut reconnect: impl FnMut(&mut C, &E) -> Result<(), E>,
        mut on_transient: impl FnMut(&E),
    ) -> Result<T, RetryError<E>> {
        let mut transient_attempts: u32 = 0;
        let mut transport_attempts: u32 = 0;
        loop {
            let error = match op(target) {
                Ok(value) => {
                    self.reset();
                    return Ok(value);
                }
                Err(error) => error,
            };
            match error.fault() {
                Fault::TransportDrop => {
                    if transport_attempts >= max_retries {
                        return Err(RetryError::Exhausted {
                            error,
                            fault: Fault::TransportDrop,
                        });
                    }
                    transport_attempts += 1;
                    self.pause(self.transport_delay(transport_attempts))?;
                    reconnect(target, &error).map_err(RetryError::Reconnect)?;
                }
                Fault::Transient => {
                    if transient_attempts >= max_retries {
                        return Err(RetryError::Exhausted {
                            error,
                            fault: Fault::Transient,
                        });
                    }
                    transient_attempts += 1;
                    on_transient(&error);
                    self.pause(self.next_shared_delay())?;
                }
                Fault::Fatal => return Err(RetryError::Fatal(error)),
            }
        }
    }

    pub fn wait(&self, delay: Duration) -> Result<(), Cancelled> {
        self.inner.cancel.sleep(delay)
    }

    fn pause<E: From<Cancelled>>(&self, delay: Duration) -> Result<(), RetryError<E>> {
        self.wait(delay)
            .map_err(|cancelled| RetryError::Reconnect(E::from(cancelled)))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/backoff/tests.rs"]
mod tests;
