/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use vandelay_migrate::flow::api::Actor;
use vandelay_migrate::flow::session::Session as Draft;
use zeroize::Zeroizing;

use crate::auth::{self, SECRET_LEN};
use crate::error::WebError;

pub const IDLE: Duration = Duration::from_secs(60 * 60);
pub const ABSOLUTE: Duration = Duration::from_secs(12 * 60 * 60);
pub const MAX_SESSIONS: usize = 64;
const LABEL_BYTES: usize = 4;

type Key = [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetimes {
    pub idle: Duration,
    pub absolute: Duration,
}

impl Default for Lifetimes {
    fn default() -> Lifetimes {
        Lifetimes {
            idle: IDLE,
            absolute: ABSOLUTE,
        }
    }
}

#[derive(Debug)]
struct Entry {
    label: Arc<str>,
    csrf: Arc<str>,
    created: Instant,
    seen: Instant,
    draft: Arc<Draft>,
}

impl Entry {
    fn authed(&self, key: Key) -> Authed {
        Authed {
            label: self.label.clone(),
            csrf: self.csrf.clone(),
            draft: self.draft.clone(),
            key,
        }
    }

    fn live(&self, now: Instant, lifetimes: Lifetimes) -> bool {
        now.saturating_duration_since(self.seen) < lifetimes.idle
            && now.saturating_duration_since(self.created) < lifetimes.absolute
    }
}

#[derive(Debug, Clone)]
pub struct Authed {
    pub label: Arc<str>,
    pub csrf: Arc<str>,
    pub draft: Arc<Draft>,
    key: Key,
}

impl Authed {
    pub fn same_session(&self, other: &Authed) -> bool {
        self.key == other.key
    }

    pub fn actor(&self) -> Actor {
        Actor::Web {
            session: self.label.as_ref().into(),
        }
    }
}

#[derive(Debug)]
pub struct Created {
    pub cookie: Zeroizing<String>,
    pub authed: Authed,
}

#[derive(Debug, Default)]
pub struct Sessions {
    entries: Mutex<HashMap<Key, Entry>>,
    lifetimes: Lifetimes,
}

impl Sessions {
    pub fn new(lifetimes: Lifetimes) -> Sessions {
        Sessions {
            entries: Mutex::default(),
            lifetimes,
        }
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<Key, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn create(&self, now: Instant, draft: Draft) -> Result<Created, WebError> {
        let cookie = auth::encode(auth::random()?.as_slice());
        let csrf = auth::encode(auth::random()?.as_slice());
        let hash = blake3::hash(cookie.as_bytes());
        let key = *hash.as_bytes();
        let hex = hash.to_hex();
        let entry = Entry {
            label: Arc::from(hex.get(..LABEL_BYTES * 2).unwrap_or(&hex)),
            csrf: Arc::from(csrf.as_str()),
            created: now,
            seen: now,
            draft: Arc::new(draft),
        };
        let authed = entry.authed(key);
        let lifetimes = self.lifetimes;
        let mut entries = self.entries();
        entries.retain(|_, entry| entry.live(now, lifetimes));
        if entries.len() >= MAX_SESSIONS
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.seen)
                .map(|(key, _)| *key)
        {
            entries.remove(&oldest);
        }
        entries.insert(key, entry);
        Ok(Created { cookie, authed })
    }

    pub fn lookup(&self, cookie: &str, now: Instant) -> Option<Authed> {
        if cookie.len() > SECRET_LEN * 2 {
            return None;
        }
        let key = *blake3::hash(cookie.as_bytes()).as_bytes();
        let lifetimes = self.lifetimes;
        let mut entries = self.entries();
        let entry = entries.get_mut(&key)?;
        if !entry.live(now, lifetimes) {
            entries.remove(&key);
            return None;
        }
        entry.seen = now;
        Some(entry.authed(key))
    }

    pub fn alive(&self, authed: &Authed, now: Instant) -> bool {
        let lifetimes = self.lifetimes;
        self.entries()
            .get(&authed.key)
            .is_some_and(|entry| entry.live(now, lifetimes))
    }

    pub fn remove(&self, authed: &Authed) {
        self.entries().remove(&authed.key);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/web/src/session/tests.rs"]
mod tests;
