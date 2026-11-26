/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod endpoint;
pub mod entra;
pub mod google;
pub mod registry;

use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use zeroize::Zeroizing;

use crate::exchange::oauth::{
    AcquiredToken, Authority, Dialect, JwtClaims, OAuthClient, OAuthError, OAuthFailure,
};
use crate::logging::Logger;
use crate::net::http::ClientOptions;
use crate::net::token::endpoint::TokenEndpoint;
use crate::net::token::entra::AppCertificate;
use crate::net::token::google::ServiceAccount;
use crate::sync::cancel::Cancel;

const REFRESH_LEAD: Duration = Duration::from_secs(5 * 60);
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);
const FALLBACK_LIFETIME: Duration = Duration::from_secs(50 * 60);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30);
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const TOKEN_ATTEMPTS: u32 = 4;
const BACKOFF_START: Duration = Duration::from_millis(500);
const BACKOFF_CAP: Duration = Duration::from_secs(8);
const MAX_TOKEN_RETRY_AFTER: Duration = Duration::from_secs(60);
const WAIT_SLICE: Duration = Duration::from_millis(250);
const DEVICE_CODE_REFRESH_ATTEMPTS: u32 = 1;

pub struct Secret(Zeroizing<Box<str>>);

#[derive(Debug, Clone)]
pub enum TokenSource {
    Static(Arc<Secret>),
    Refreshing(Arc<TokenCache>),
    Shared {
        cache: Arc<TokenCache>,
        cancel: Cancel,
    },
}

#[derive(Debug)]
pub struct EntraApp {
    pub authority: Authority,
    pub client_id: Box<str>,
    pub scope: &'static str,
    pub dialect: Dialect,
}

#[derive(Debug)]
pub enum Grant {
    ClientSecret {
        app: EntraApp,
        secret: Secret,
    },
    ClientCertificate {
        app: EntraApp,
        certificate: Arc<AppCertificate>,
    },
    DeviceCode {
        app: EntraApp,
    },
    GoogleJwt {
        account: Arc<ServiceAccount>,
        subject: Box<str>,
        scope: Box<str>,
    },
}

#[derive(Debug)]
pub enum AppCredential {
    Secret(Secret),
    Certificate(Arc<AppCertificate>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenIdentity {
    pub tenant_id: Option<String>,
    pub upn: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug)]
pub struct TokenCache {
    grant: Grant,
    options: ClientOptions,
    state: Mutex<CacheState>,
    settled: Condvar,
}

#[derive(Debug, Default)]
struct CacheState {
    access: Option<Cached>,
    refresh: Option<Arc<Secret>>,
    refreshing: bool,
    failure: Option<Failure>,
}

#[derive(Debug)]
struct Cached {
    token: Arc<Secret>,
    refresh_at: Instant,
    usable_until: Instant,
}

#[derive(Debug)]
struct Failure {
    error: OAuthError,
    retry_at: Option<Instant>,
}

struct Flight<'a> {
    cache: &'a TokenCache,
    landed: bool,
}

impl Secret {
    pub fn new(value: String) -> Secret {
        let value = Zeroizing::new(value);
        Secret::from(value.as_str())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Secret {
        Secret::new(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Secret {
        Secret(Zeroizing::new(Box::from(value)))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl TokenSource {
    pub fn fixed(token: impl Into<Secret>) -> TokenSource {
        TokenSource::Static(Arc::new(token.into()))
    }

    pub fn token(&self) -> Result<Arc<Secret>, OAuthError> {
        match self {
            TokenSource::Static(token) => Ok(token.clone()),
            TokenSource::Refreshing(cache) => cache.token(),
            TokenSource::Shared { cache, cancel } => cache.token_for(cancel),
        }
    }

    pub fn prepare(&self) -> Result<(), OAuthError> {
        match self {
            TokenSource::Static(_) => Ok(()),
            TokenSource::Refreshing(_) | TokenSource::Shared { .. } => self.token().map(drop),
        }
    }

    pub fn invalidate(&self, stale: &Arc<Secret>) {
        if let TokenSource::Refreshing(cache) | TokenSource::Shared { cache, .. } = self {
            cache.invalidate(stale);
        }
    }

    pub fn is_refreshing(&self) -> bool {
        matches!(
            self,
            TokenSource::Refreshing(_) | TokenSource::Shared { .. }
        )
    }
}

impl Grant {
    fn acquire(
        &self,
        options: &ClientOptions,
        refresh: Option<&Secret>,
    ) -> Result<AcquiredToken, OAuthError> {
        match self {
            Grant::ClientSecret { app, secret } => {
                app.client(options).client_credentials(secret.expose())
            }
            Grant::ClientCertificate { app, certificate } => {
                let assertion = certificate
                    .assertion(&app.client_id, &app.authority.token_endpoint(), unix_now())
                    .map_err(|e| OAuthError::refused(e.to_string()))?;
                app.client(options).client_assertion(&assertion)
            }
            Grant::DeviceCode { app } => match refresh {
                Some(refresh) => app
                    .client(options)
                    .refresh(refresh.expose(), DEVICE_CODE_REFRESH_ATTEMPTS),
                None => app.client(options).device_code(),
            },
            Grant::GoogleJwt {
                account,
                subject,
                scope,
            } => account.exchange(
                &TokenEndpoint::new(options.clone()),
                subject,
                scope,
                unix_now(),
            ),
        }
    }

    fn is_interactive(&self, refresh: Option<&Secret>) -> bool {
        matches!(self, Grant::DeviceCode { .. }) && refresh.is_none()
    }
}

impl AppCredential {
    pub fn grant(&self, app: EntraApp) -> Grant {
        match self {
            AppCredential::Secret(secret) => Grant::ClientSecret {
                app,
                secret: Secret::from(secret.expose()),
            },
            AppCredential::Certificate(certificate) => Grant::ClientCertificate {
                app,
                certificate: certificate.clone(),
            },
        }
    }
}

impl EntraApp {
    fn client(&self, options: &ClientOptions) -> OAuthClient<'_> {
        OAuthClient::new(
            options.clone(),
            &self.authority,
            &self.client_id,
            self.scope,
            self.dialect,
        )
    }
}

impl TokenIdentity {
    pub fn decode(token: &Secret) -> TokenIdentity {
        JwtClaims::decode(token.expose())
            .map(|claims| TokenIdentity {
                tenant_id: claims.tenant_id,
                upn: claims.upn,
                name: claims.name,
            })
            .unwrap_or_default()
    }

    fn of(token: &AcquiredToken) -> TokenIdentity {
        TokenIdentity {
            tenant_id: token.tenant_id.clone(),
            upn: token.upn.clone(),
            name: token.name.clone(),
        }
    }
}

impl Cached {
    fn usable(&self, now: Instant) -> bool {
        now < self.usable_until
    }
}

impl Failure {
    fn blocks(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|retry_at| now < retry_at)
    }
}

impl TokenCache {
    pub fn new(grant: Grant, options: ClientOptions) -> TokenCache {
        TokenCache {
            grant,
            options: options.ungated(),
            state: Mutex::new(CacheState::default()),
            settled: Condvar::new(),
        }
    }

    pub fn start(
        grant: Grant,
        options: ClientOptions,
    ) -> Result<(TokenCache, TokenIdentity), OAuthError> {
        let cache = TokenCache::new(grant, options);
        let acquired = cache.acquire(None, &cache.options.cancel)?;
        let identity = TokenIdentity::of(&acquired);
        cache
            .lock()
            .store(acquired, Instant::now(), &cache.options.logger);
        Ok((cache, identity))
    }

    pub fn token(&self) -> Result<Arc<Secret>, OAuthError> {
        self.token_for(&self.options.cancel)
    }

    fn token_for(&self, cancel: &Cancel) -> Result<Arc<Secret>, OAuthError> {
        let mut state = self.lock();
        loop {
            let now = Instant::now();
            if let Some(cached) = &state.access
                && now < cached.refresh_at
            {
                return Ok(cached.token.clone());
            }
            let blocked = state.failure.as_ref().is_some_and(|f| f.blocks(now));
            if !state.refreshing && !blocked {
                break;
            }
            if let Some(cached) = state.access.as_ref().filter(|c| c.usable(now)) {
                return Ok(cached.token.clone());
            }
            if !state.refreshing
                && let Some(failure) = &state.failure
            {
                return Err(failure.error.clone());
            }
            self.check_cancel(cancel)?;
            state = self
                .settled
                .wait_timeout(state, WAIT_SLICE)
                .map_or_else(|e| e.into_inner().0, |(guard, _)| guard);
        }
        state.refreshing = true;
        let refresh = state.refresh.clone();
        drop(state);
        let mut flight = Flight {
            cache: self,
            landed: false,
        };
        let result = self.acquire(refresh.as_deref(), cancel);
        let mut state = self.lock();
        flight.landed = true;
        state.refreshing = false;
        self.settled.notify_all();
        let now = Instant::now();
        let error = match result {
            Ok(acquired) => {
                state.failure = None;
                return Ok(state.store(acquired, now, &self.options.logger));
            }
            Err(error) => error,
        };
        let retry_at = match error.1 {
            OAuthFailure::Refused => None,
            OAuthFailure::Transient { .. } | OAuthFailure::Cancelled => {
                Some(now + RETRY_AFTER_FAILURE)
            }
        };
        if error.1 != OAuthFailure::Cancelled {
            state.failure = Some(Failure {
                error: error.clone(),
                retry_at,
            });
        }
        match state.access.as_ref().filter(|c| c.usable(now)) {
            Some(cached) => {
                if error.1 != OAuthFailure::Cancelled {
                    self.options.logger.warn(format_args!(
                        "Token refresh failed, the current token stays in use until it expires: {error}"
                    ));
                }
                Ok(cached.token.clone())
            }
            None => Err(error),
        }
    }

    pub fn invalidate(&self, stale: &Arc<Secret>) {
        let mut state = self.lock();
        if state
            .access
            .as_ref()
            .is_some_and(|cached| Arc::ptr_eq(&cached.token, stale))
        {
            state.access = None;
        }
    }

    fn refused(&self) -> bool {
        self.lock()
            .failure
            .as_ref()
            .is_some_and(|failure| failure.retry_at.is_none())
    }

    fn acquire(
        &self,
        refresh: Option<&Secret>,
        cancel: &Cancel,
    ) -> Result<AcquiredToken, OAuthError> {
        let mut delay = BACKOFF_START;
        let mut attempt = 1;
        loop {
            let error = match self.grant.acquire(&self.options, refresh) {
                Ok(acquired) => return Ok(acquired),
                Err(error) => error,
            };
            let OAuthFailure::Transient { retry_after } = error.1 else {
                return Err(error);
            };
            if attempt >= TOKEN_ATTEMPTS || self.grant.is_interactive(refresh) {
                return Err(error);
            }
            let pause = retry_after.unwrap_or(delay).min(MAX_TOKEN_RETRY_AFTER);
            self.options.logger.info(format_args!(
                "Retrying the token request in {} ms: {error}",
                pause.as_millis()
            ));
            self.check_cancel(cancel)?;
            cancel.sleep(pause)?;
            delay = (delay * 2).min(BACKOFF_CAP);
            attempt += 1;
        }
    }

    fn check_cancel(&self, cancel: &Cancel) -> Result<(), OAuthError> {
        self.options.cancel.poll()?;
        Ok(cancel.poll()?)
    }

    fn lock(&self) -> MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        if !self.landed {
            self.cache.lock().refreshing = false;
            self.cache.settled.notify_all();
        }
    }
}

impl CacheState {
    fn store(&mut self, acquired: AcquiredToken, now: Instant, logger: &Logger) -> Arc<Secret> {
        let unix = unix_now();
        let lifetime = acquired
            .deadline_unix(unix)
            .map_or(FALLBACK_LIFETIME, |deadline| {
                Duration::from_secs(deadline.saturating_sub(unix))
            });
        if lifetime < EXPIRY_MARGIN {
            logger.warn(format_args!(
                "The token endpoint issued a token valid for {} s; check the system clock",
                lifetime.as_secs()
            ));
        }
        let refresh_in = lifetime
            .saturating_sub(REFRESH_LEAD)
            .max(lifetime / 2)
            .max(MIN_REFRESH_INTERVAL);
        let usable_for = lifetime.saturating_sub(EXPIRY_MARGIN.min(lifetime / 2));
        if let Some(refresh) = acquired.refresh_token {
            self.refresh = Some(Arc::new(Secret::new(refresh)));
        }
        let token = Arc::new(Secret::new(acquired.access_token));
        self.access = Some(Cached {
            token: token.clone(),
            refresh_at: now + refresh_in,
            usable_until: now + usable_for,
        });
        token
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/token/tests.rs"]
mod tests;
