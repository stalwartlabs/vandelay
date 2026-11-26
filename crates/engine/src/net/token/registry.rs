/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::logging::Logger;
use crate::net::budget::Budget;
use crate::net::http::{ClientOptions, TlsPolicy};
use crate::net::retry::RetryPolicy;
use crate::net::token::{Grant, Secret, TOKEN_ATTEMPTS, TokenCache, TokenSource};
use crate::sync::cancel::Cancel;

const SESSION_MARGIN: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct Tokens(Arc<Registry>);

struct Registry {
    options: ClientOptions,
    caches: Mutex<HashMap<Grantee, Held>>,
    sessions: Mutex<HashMap<Grantee, HeldSession>>,
}

struct Held {
    credential: CredentialDigest,
    cache: Arc<TokenCache>,
}

struct HeldSession {
    credential: CredentialDigest,
    session: Arc<SessionToken>,
}

#[derive(Default)]
pub struct SessionToken(Mutex<Option<Issued>>);

struct Issued {
    token: Arc<Secret>,
    refresh_at: Option<Instant>,
}

pub struct TokenKey {
    grantee: Grantee,
    credential: CredentialDigest,
}

#[derive(PartialEq, Eq, Hash)]
struct Grantee {
    authority: Box<str>,
    client_id: Box<str>,
    scope: Box<str>,
    subject: Option<Box<str>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CredentialDigest([u8; blake3::OUT_LEN]);

impl Tokens {
    pub fn new(cancel: Cancel, logger: Logger) -> Tokens {
        Tokens(Arc::new(Registry {
            options: ClientOptions {
                retry: RetryPolicy::new(TOKEN_ATTEMPTS),
                tls: TlsPolicy::Verify,
                logger,
                budget: Budget::default(),
                cancel,
            },
            caches: Mutex::default(),
            sessions: Mutex::default(),
        }))
    }

    pub fn session(&self, key: TokenKey) -> Arc<SessionToken> {
        let mut sessions = self
            .0
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let held = sessions.entry(key.grantee).or_insert_with(|| HeldSession {
            credential: key.credential,
            session: Arc::default(),
        });
        if held.credential != key.credential {
            *held = HeldSession {
                credential: key.credential,
                session: Arc::default(),
            };
        }
        held.session.clone()
    }

    pub fn source<E>(
        &self,
        key: TokenKey,
        cancel: &Cancel,
        grant: impl FnOnce() -> Result<Grant, E>,
    ) -> Result<TokenSource, E> {
        let cache = match self.cached(&key) {
            Some(cache) => cache,
            None => self.insert(key, TokenCache::new(grant()?, self.0.options.clone())),
        };
        Ok(TokenSource::Shared {
            cache,
            cancel: cancel.clone(),
        })
    }

    pub fn clear(&self) {
        self.lock().clear();
        self.0
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn cached(&self, key: &TokenKey) -> Option<Arc<TokenCache>> {
        self.lock()
            .get(&key.grantee)
            .filter(|entry| entry.serves(key.credential))
            .map(|entry| entry.cache.clone())
    }

    fn insert(&self, key: TokenKey, fresh: TokenCache) -> Arc<TokenCache> {
        let mut caches = self.lock();
        if let Some(held) = caches
            .get(&key.grantee)
            .filter(|held| held.serves(key.credential))
        {
            return held.cache.clone();
        }
        let cache = Arc::new(fresh);
        caches.insert(
            key.grantee,
            Held {
                credential: key.credential,
                cache: cache.clone(),
            },
        );
        cache
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Grantee, Held>> {
        self.0.caches.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tokens")
            .field("caches", &self.lock().len())
            .finish()
    }
}

impl TokenKey {
    pub fn new(
        authority: &str,
        client_id: &str,
        scope: &str,
        subject: Option<&str>,
        credential: CredentialDigest,
    ) -> TokenKey {
        TokenKey {
            grantee: Grantee {
                authority: authority.into(),
                client_id: client_id.into(),
                scope: scope.into(),
                subject: subject.map(Box::from),
            },
            credential,
        }
    }
}

impl Held {
    fn serves(&self, credential: CredentialDigest) -> bool {
        self.credential == credential && !self.cache.refused()
    }
}

impl SessionToken {
    pub fn token<E>(
        &self,
        sign_in: impl FnOnce() -> Result<(Secret, Option<Duration>), E>,
    ) -> Result<Arc<Secret>, E> {
        let mut state = self.lock();
        let now = Instant::now();
        if let Some(issued) = state
            .as_ref()
            .filter(|issued| issued.refresh_at.is_none_or(|at| now < at))
        {
            return Ok(issued.token.clone());
        }
        let (token, lifetime) = sign_in()?;
        let token = Arc::new(token);
        *state = Some(Issued {
            token: token.clone(),
            refresh_at: lifetime
                .and_then(|lifetime| now.checked_add(lifetime.saturating_sub(SESSION_MARGIN))),
        });
        Ok(token)
    }

    pub fn invalidate(&self, stale: &Arc<Secret>) {
        let mut state = self.lock();
        if state
            .as_ref()
            .is_some_and(|issued| Arc::ptr_eq(&issued.token, stale))
        {
            *state = None;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Issued>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl CredentialDigest {
    pub fn secret(secret: &Secret) -> CredentialDigest {
        CredentialDigest::of(b"secret", &[secret.expose().as_bytes()])
    }

    pub fn certificate(certificate: &[u8], key: &Secret) -> CredentialDigest {
        CredentialDigest::of(b"certificate", &[certificate, key.expose().as_bytes()])
    }

    pub fn key_file(contents: &[u8]) -> CredentialDigest {
        CredentialDigest::of(b"key-file", &[contents])
    }

    fn of(kind: &[u8], parts: &[&[u8]]) -> CredentialDigest {
        let mut hasher = blake3::Hasher::new();
        hasher.update(kind);
        for part in parts {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        CredentialDigest(*hasher.finalize().as_bytes())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/token/registry/tests.rs"]
mod tests;
