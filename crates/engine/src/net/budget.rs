/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, BufRead, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use smallvec::SmallVec;

use crate::net::http::TlsPolicy;
use crate::net::retry::RateLimit;
use crate::sync::cancel::{CANCEL_POLL, Cancel, Cancelled};

const INLINE_GATES: usize = 2;
pub const DEFAULT_REQUESTS: u64 = 8;
pub const DEFAULT_CONNECTIONS: u64 = 8;

#[derive(Debug, Clone, Default)]
pub struct Budgets(Arc<Mutex<HashMap<BudgetKey, Arc<Gate>>>>);

#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum BudgetKey {
    Host(Box<str>),
    Tenant(Box<str>),
    GraphMailbox { tenant: Box<str>, mailbox: Box<str> },
    GoogleUser { project: Box<str>, user: Box<str> },
}

impl BudgetKey {
    pub fn origin(scheme: &str, host: &str, port: u16) -> BudgetKey {
        let bare = TlsPolicy::bare_host(host);
        let mut origin = String::with_capacity(scheme.len() + bare.len() + 12);
        origin.push_str(scheme);
        origin.push_str("://");
        let bracketed = bare.contains(':');
        if bracketed {
            origin.push('[');
        }
        origin.push_str(bare);
        if bracketed {
            origin.push(']');
        }
        let _ = write!(origin, ":{port}");
        origin.make_ascii_lowercase();
        BudgetKey::Host(origin.into_boxed_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetLimits {
    pub requests: u64,
    pub connections: u64,
}

impl Default for BudgetLimits {
    fn default() -> BudgetLimits {
        BudgetLimits {
            requests: DEFAULT_REQUESTS,
            connections: DEFAULT_CONNECTIONS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleScope {
    Innermost,
    Host,
}

#[derive(Debug)]
pub struct Gate {
    requests: Slots,
    connections: Slots,
    rate: RateLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Requests,
    Connections,
}

#[derive(Debug)]
pub(crate) struct Slots {
    state: Mutex<Occupancy>,
    cond: Condvar,
}

#[derive(Debug)]
struct Occupancy {
    capacity: u64,
    used: u64,
    waiting: u64,
}

#[derive(Debug, Default)]
pub struct AccountMeter {
    pub bytes: AtomicU64,
}

#[derive(Debug, Clone, Default)]
pub struct Budget {
    gates: SmallVec<[Arc<Gate>; INLINE_GATES]>,
    host: Option<usize>,
    meter: Option<Arc<AccountMeter>>,
}

#[derive(Debug)]
pub struct Permit {
    held: SmallVec<[Arc<Gate>; INLINE_GATES]>,
    lane: Lane,
    meter: Option<Arc<AccountMeter>>,
}

pub struct Metered<'p, R> {
    inner: R,
    permit: Option<&'p Permit>,
    bytes: u64,
}

impl Budgets {
    pub fn budget(
        &self,
        keys: &[BudgetKey],
        limits: &BudgetLimits,
        meter: Option<Arc<AccountMeter>>,
    ) -> Budget {
        self.build(keys.iter().map(|key| (key, limits)), meter)
    }

    pub fn budget_with(
        &self,
        keyed: &[(BudgetKey, BudgetLimits)],
        meter: Option<Arc<AccountMeter>>,
    ) -> Budget {
        self.build(keyed.iter().map(|(key, limits)| (key, limits)), meter)
    }

    fn build<'a>(
        &self,
        keyed: impl Iterator<Item = (&'a BudgetKey, &'a BudgetLimits)>,
        meter: Option<Arc<AccountMeter>>,
    ) -> Budget {
        let mut sorted: SmallVec<[(&BudgetKey, &BudgetLimits); INLINE_GATES]> = keyed.collect();
        sorted.sort_unstable_by(|left, right| left.0.cmp(right.0));
        let mut gates: SmallVec<[Arc<Gate>; INLINE_GATES]> = SmallVec::with_capacity(sorted.len());
        let mut host = None;
        let mut previous = None;
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for (key, limits) in sorted {
            if previous == Some(key) {
                if let Some(gate) = gates.last() {
                    gate.lower(limits);
                }
                continue;
            }
            previous = Some(key);
            let gate = match map.get(key) {
                Some(gate) => {
                    gate.lower(limits);
                    gate.clone()
                }
                None => {
                    let gate = Arc::new(Gate::new(limits));
                    map.insert(key.clone(), gate.clone());
                    gate
                }
            };
            if host.is_none() && matches!(key, BudgetKey::Host(_)) {
                host = Some(gates.len());
            }
            gates.push(gate);
        }
        Budget { gates, host, meter }
    }
}

impl Gate {
    fn new(limits: &BudgetLimits) -> Gate {
        Gate {
            requests: Slots::new(limits.requests),
            connections: Slots::new(limits.connections),
            rate: RateLimit::new(),
        }
    }

    fn lower(&self, limits: &BudgetLimits) {
        self.requests.lower(limits.requests);
        self.connections.lower(limits.connections);
    }

    fn slots(&self, lane: Lane) -> &Slots {
        match lane {
            Lane::Requests => &self.requests,
            Lane::Connections => &self.connections,
        }
    }
}

impl Slots {
    pub(crate) fn new(capacity: u64) -> Slots {
        Slots {
            state: Mutex::new(Occupancy {
                capacity: capacity.max(1),
                used: 0,
                waiting: 0,
            }),
            cond: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Occupancy> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn acquire(&self, cancel: &Cancel) -> Result<(), Cancelled> {
        let mut state = self.lock();
        state.waiting += 1;
        while state.used >= state.capacity {
            if let Err(cancelled) = cancel.poll() {
                state.waiting -= 1;
                return Err(cancelled);
            }
            state = self
                .cond
                .wait_timeout(state, CANCEL_POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        state.waiting -= 1;
        state.used += 1;
        Ok(())
    }

    fn try_acquire(&self) -> bool {
        let mut state = self.lock();
        let free = state.used + state.waiting < state.capacity;
        if free {
            state.used += 1;
        }
        free
    }

    fn lower(&self, capacity: u64) {
        let mut state = self.lock();
        state.capacity = state.capacity.min(capacity.max(1));
    }

    pub(crate) fn release(&self) {
        let mut state = self.lock();
        state.used = state.used.saturating_sub(1);
        self.cond.notify_one();
    }
}

impl Budget {
    pub fn request(&self, cancel: &Cancel) -> Result<Permit, Cancelled> {
        self.acquire(Lane::Requests, cancel)
    }

    pub fn connection(&self, cancel: &Cancel) -> Result<Permit, Cancelled> {
        self.acquire(Lane::Connections, cancel)
    }

    pub fn is_gated(&self) -> bool {
        !self.gates.is_empty()
    }

    pub fn rate(&self, scope: ThrottleScope) -> Option<&RateLimit> {
        let gate = match (scope, self.host) {
            (ThrottleScope::Host, Some(host)) => self.gates.get(host),
            (ThrottleScope::Host, None) | (ThrottleScope::Innermost, _) => self.gates.last(),
        };
        gate.map(|gate| &gate.rate)
    }

    pub fn cooling(&self) -> bool {
        self.gates
            .iter()
            .any(|gate| gate.rate.cooldown().remaining().is_some())
    }

    pub fn cooldown(&self, cancel: &Cancel) -> Result<(), Cancelled> {
        self.gates
            .iter()
            .try_for_each(|gate| gate.rate.cooldown().wait(cancel))
    }

    pub fn try_connection(&self) -> Option<Permit> {
        let mut permit = self.empty(Lane::Connections);
        for gate in &self.gates {
            if !gate.connections.try_acquire() {
                return None;
            }
            permit.held.push(gate.clone());
        }
        Some(permit)
    }

    fn acquire(&self, lane: Lane, cancel: &Cancel) -> Result<Permit, Cancelled> {
        let mut permit = self.empty(lane);
        for gate in &self.gates {
            gate.slots(lane).acquire(cancel)?;
            permit.held.push(gate.clone());
        }
        Ok(permit)
    }

    fn empty(&self, lane: Lane) -> Permit {
        Permit {
            held: SmallVec::new(),
            lane,
            meter: self.meter.clone(),
        }
    }
}

impl Permit {
    pub fn read(&self, bytes: u64) {
        if let Some(meter) = &self.meter {
            meter.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }
}

impl<'p, R> Metered<'p, R> {
    pub fn new(inner: R, permit: Option<&'p Permit>) -> Metered<'p, R> {
        Metered {
            inner,
            permit,
            bytes: 0,
        }
    }
}

impl<R: Read> Read for Metered<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Metered<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.bytes += amount as u64;
        self.inner.consume(amount);
    }
}

impl<R> Drop for Metered<'_, R> {
    fn drop(&mut self) {
        if let Some(permit) = self.permit {
            permit.read(self.bytes);
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        while let Some(gate) = self.held.pop() {
            gate.slots(self.lane).release();
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/budget/tests.rs"]
mod tests;
