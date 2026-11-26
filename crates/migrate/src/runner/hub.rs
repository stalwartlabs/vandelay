/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::VecDeque;
use std::sync::{Arc, Weak};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use serde::{Deserialize, Serialize};

use crate::control::EventFilter;
use crate::control::frame::StreamCloser;
use crate::flow::event::{ApiEvent, Delivery};
use crate::jobs::AccountId;

pub const SUBSCRIBER_CAPACITY: usize = 1024;
pub const RING_CAPACITY: usize = 10_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub running: u64,
    pub bytes: u64,
    pub throttled: u64,
    pub failed: u64,
}

#[derive(Debug)]
pub struct Hub {
    seq: u64,
    ring: VecDeque<ApiEvent>,
    sticky: Vec<ApiEvent>,
    subscribers: Vec<Subscriber>,
}

#[derive(Debug)]
struct Subscriber {
    filter: EventFilter,
    tx: Sender<ApiEvent>,
    alive: Weak<()>,
}

#[derive(Debug)]
pub struct Subscription {
    events: Receiver<ApiEvent>,
    seq: u64,
    _holder: Holder,
}

#[derive(Debug)]
enum Holder {
    Hub { _alive: Arc<()> },
    Remote { _closer: StreamCloser },
}

impl Subscription {
    pub(crate) fn remote(
        events: Receiver<ApiEvent>,
        seq: u64,
        closer: StreamCloser,
    ) -> Subscription {
        Subscription {
            events,
            seq,
            _holder: Holder::Remote { _closer: closer },
        }
    }

    pub fn events(&self) -> &Receiver<ApiEvent> {
        &self.events
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }
}

impl Subscriber {
    fn is_alive(&self) -> bool {
        self.alive.strong_count() > 0
    }

    fn offer(&self, event: &ApiEvent) -> bool {
        if !self.is_alive() {
            return false;
        }
        if !self.filter.matches(event) {
            return true;
        }
        match self.tx.try_send(event.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(event)) => event.delivery() == Delivery::Droppable,
            Err(TrySendError::Disconnected(_)) => false,
        }
    }
}

impl Hub {
    pub fn new(last_seq: u64) -> Hub {
        Hub {
            seq: last_seq,
            ring: VecDeque::new(),
            sticky: Vec::new(),
            subscribers: Vec::new(),
        }
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn subscribers(&mut self) -> usize {
        self.subscribers.retain(Subscriber::is_alive);
        self.subscribers.len()
    }

    pub fn watching(&self, account: Option<AccountId>) -> bool {
        self.subscribers
            .iter()
            .any(|subscriber| subscriber.is_alive() && subscriber.filter.covers(account))
    }

    pub fn publish(&mut self, event: impl FnOnce(u64) -> ApiEvent) {
        self.seq = self.seq.saturating_add(1);
        let event = event(self.seq);
        self.subscribers
            .retain(|subscriber| subscriber.offer(&event));
        if self.ring.len() == RING_CAPACITY {
            self.ring.pop_front();
        }
        self.ring.push_back(event);
    }

    pub fn publish_sticky(&mut self, event: impl FnOnce(u64) -> ApiEvent) {
        self.publish(event);
        if let Some(event) = self.ring.back() {
            self.sticky.push(event.clone());
        }
    }

    pub fn unstick(&mut self, keep: impl FnMut(&ApiEvent) -> bool) {
        self.sticky.retain(keep);
    }

    pub(super) fn close_prompt(&mut self, id: u64) {
        self.unstick(|event| !matches!(event, ApiEvent::Prompt { prompt, .. } if prompt.id == id));
        self.publish(|seq| ApiEvent::PromptClosed { seq, id });
    }

    pub fn subscribe(&mut self, filter: EventFilter, after: Option<u64>) -> Subscription {
        let (tx, events) = bounded(SUBSCRIBER_CAPACITY);
        let stuck = |upto: u64| {
            self.sticky
                .iter()
                .filter(move |event| event.seq() <= upto)
                .filter(|event| filter.matches(event))
        };
        let missed = |after: u64| {
            self.ring
                .iter()
                .skip_while(move |event| event.seq() <= after)
                .filter(|event| filter.matches(event))
        };
        match after {
            Some(after)
                if self.in_ring(after)
                    && stuck(after).count() + missed(after).count() < SUBSCRIBER_CAPACITY =>
            {
                for event in stuck(after).chain(missed(after)) {
                    let _ = tx.try_send(event.clone());
                }
            }
            after => {
                if after.is_some() {
                    let _ = tx.try_send(ApiEvent::Resync { seq: self.seq });
                }
                for event in stuck(u64::MAX) {
                    let _ = tx.try_send(event.clone());
                }
            }
        }
        let alive = Arc::new(());
        self.subscribers.push(Subscriber {
            filter,
            tx,
            alive: Arc::downgrade(&alive),
        });
        Subscription {
            events,
            seq: self.seq,
            _holder: Holder::Hub { _alive: alive },
        }
    }

    fn in_ring(&self, after: u64) -> bool {
        let oldest = self
            .ring
            .front()
            .map_or(self.seq.saturating_add(1), ApiEvent::seq);
        after <= self.seq && after.saturating_add(1) >= oldest
    }
}

impl Default for Hub {
    fn default() -> Hub {
        Hub::new(0)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/runner/hub/tests.rs"]
mod tests;
