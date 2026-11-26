/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Coalescer<K, T> {
    window: Duration,
    last: HashMap<K, Instant>,
    pending: HashMap<K, (Instant, T)>,
    next: Option<Instant>,
}

impl<K: Copy + Eq + Hash, T> Coalescer<K, T> {
    pub fn new(window: Duration) -> Coalescer<K, T> {
        Coalescer {
            window,
            last: HashMap::new(),
            pending: HashMap::new(),
            next: None,
        }
    }

    pub fn offer(&mut self, key: K, item: T, now: Instant) -> Option<T> {
        let due = self
            .last
            .get(&key)
            .map(|last| *last + self.window)
            .filter(|due| *due > now);
        match due {
            Some(due) => {
                self.pending.insert(key, (due, item));
                self.next = Some(self.next.map_or(due, |next| next.min(due)));
                None
            }
            None => {
                self.last.insert(key, now);
                self.pending.remove(&key);
                Some(item)
            }
        }
    }

    pub fn next(&self) -> Option<Instant> {
        self.next
    }

    pub fn due(&mut self, now: Instant, mut emit: impl FnMut(K, T)) {
        let window = self.window;
        for (key, (_, item)) in self.pending.extract_if(|_, (due, _)| *due <= now) {
            self.last.insert(key, now);
            emit(key, item);
        }
        self.next = self.pending.values().map(|(due, _)| *due).min();
        let pending = &self.pending;
        self.last.retain(|key, last| {
            now.saturating_duration_since(*last) < window || pending.contains_key(key)
        });
    }

    pub fn drain(&mut self, mut emit: impl FnMut(K, T)) {
        for (key, (_, item)) in self.pending.drain() {
            emit(key, item);
        }
        self.last.clear();
        self.next = None;
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/events/coalesce/tests.rs"]
mod tests;
