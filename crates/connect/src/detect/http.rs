/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io::Read;
use std::time::Duration;

use serde::Deserialize;
use smallvec::SmallVec;
use ureq::Body;
use ureq::http::Response;
use ureq::http::header::{CONTENT_TYPE, LOCATION};
use url::Url;
use vandelay_engine::logging::Logger;
use vandelay_engine::net::budget::Budget;
use vandelay_engine::net::http::{
    AgentProfile, ClientOptions, HttpCore, Methods, Redirects, TlsPolicy, TransportError,
};
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::sync::cancel::Cancel;

use super::autoconfig::ClientConfig;
use super::autodiscover::{self, Pox};
use super::classify::{FINGERPRINTS, Hint, HttpResponse};
use super::{Confidence, Detected, Probe, ProbeError};
use crate::microsoft::plan::is_guid;

pub const MICROSOFT_AUTHORITY: &str = "https://login.microsoftonline.com/";
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
pub const PROBE_DEADLINE: Duration = Duration::from_secs(10);
const MAX_BODY: u64 = 256 * 1024;
const INLINE_HEADERS: usize = 24;
const JSON_MEDIA_TYPE: &str = "application/json";
const XML_CONTENT_TYPE: &str = "text/xml; charset=utf-8";
const UNASSIGNED_WELL_KNOWN: &str = "/.well-known/vandelay-unassigned";
const OPENID_CONFIGURATION: [&str; 3] = ["v2.0", ".well-known", "openid-configuration"];
const PROFILE: AgentProfile = AgentProfile {
    redirects: Redirects::Manual,
    methods: Methods::Standard,
    max_body: MAX_BODY,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WellKnown {
    Jmap,
    Caldav,
    Carddav,
}

pub struct HttpProber {
    core: HttpCore,
    deadline: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched<T> {
    Found(T),
    Missing,
    Redirected(Option<Box<str>>),
}

#[derive(Deserialize)]
struct OpenIdConfiguration {
    token_endpoint: Box<str>,
}

impl WellKnown {
    const fn path(self) -> &'static str {
        match self {
            WellKnown::Jmap => "/.well-known/jmap",
            WellKnown::Caldav => "/.well-known/caldav",
            WellKnown::Carddav => "/.well-known/carddav",
        }
    }

    pub const fn probe(self) -> Probe {
        match self {
            WellKnown::Jmap => Probe::WellKnownJmap,
            WellKnown::Caldav => Probe::WellKnownCaldav,
            WellKnown::Carddav => Probe::WellKnownCarddav,
        }
    }
}

impl HttpProber {
    pub fn new(tls: TlsPolicy, logger: Logger, cancel: Cancel) -> HttpProber {
        HttpProber::with_deadline(tls, logger, cancel, PROBE_DEADLINE)
    }

    pub fn with_deadline(
        tls: TlsPolicy,
        logger: Logger,
        cancel: Cancel,
        deadline: Duration,
    ) -> HttpProber {
        let mut retry = RetryPolicy::new(0);
        retry.io_timeout = PROBE_TIMEOUT;
        HttpProber {
            core: HttpCore::new(
                ClientOptions {
                    retry,
                    tls,
                    logger,
                    budget: Budget::default(),
                    cancel,
                },
                PROFILE,
            ),
            deadline,
        }
    }

    pub fn fingerprints(&self, base: &Url) -> Result<Vec<Hint>, ProbeError> {
        let mut hints = Vec::new();
        let mut reached = false;
        for group in FINGERPRINTS.chunk_by(|a, b| a.path == b.path) {
            let Some(first) = group.first() else {
                continue;
            };
            let url = base
                .join(first.path)
                .map_err(|_| ProbeError::Url(base.as_str().into()))?;
            let mut response = match self.get(&url) {
                Ok(response) => response,
                Err(ProbeError::Transport { .. }) if reached => continue,
                Err(error) => return Err(error),
            };
            reached = true;
            let body = self.prefix(&mut response);
            let headers: SmallVec<[(&str, &str); INLINE_HEADERS]> = response
                .headers()
                .iter()
                .filter_map(|(name, value)| Some((name.as_str(), value.to_str().ok()?)))
                .collect();
            let view = HttpResponse {
                status: response.status().as_u16(),
                headers: &headers,
                body: &body,
            };
            hints.extend(
                group
                    .iter()
                    .filter_map(|fingerprint| fingerprint.matches(&view)),
            );
        }
        Ok(hints)
    }

    pub fn well_known(
        &self,
        base: &Url,
        kind: WellKnown,
    ) -> Result<Option<Detected<Url>>, ProbeError> {
        let url = base
            .join(kind.path())
            .map_err(|_| ProbeError::Url(base.as_str().into()))?;
        let response = self.get(&url)?;
        let status = response.status();
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        let value = if status.is_redirection() {
            header(LOCATION)
                .and_then(|location| url.join(location).ok())
                .filter(|location| !self.redirects_anything_to(base, location))
        } else if status.is_success()
            && kind == WellKnown::Jmap
            && header(CONTENT_TYPE).is_some_and(|value| {
                value
                    .split(';')
                    .next()
                    .is_some_and(|media| media.trim().eq_ignore_ascii_case(JSON_MEDIA_TYPE))
            })
        {
            Some(url)
        } else {
            None
        };
        Ok(value.map(|value| Detected {
            value,
            probe: kind.probe(),
            confidence: Confidence::Medium,
        }))
    }

    fn redirects_anything_to(&self, base: &Url, location: &Url) -> bool {
        let Ok(control) = base.join(UNASSIGNED_WELL_KNOWN) else {
            return false;
        };
        self.get(&control).is_ok_and(|response| {
            response.status().is_redirection()
                && response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|target| control.join(target).ok())
                    .is_some_and(|target| target == *location)
        })
    }

    pub fn microsoft_tenant(
        &self,
        authority: &Url,
        domain: &str,
    ) -> Result<Option<Detected<Box<str>>>, ProbeError> {
        let mut url = authority.clone();
        url.path_segments_mut()
            .map_err(|()| ProbeError::Url(authority.as_str().into()))?
            .pop_if_empty()
            .push(domain)
            .extend(OPENID_CONFIGURATION);
        let mut response = self.get(&url)?;
        if !response.status().is_success() {
            return Ok(None);
        }
        let body = self.body(&mut response);
        let Ok(configuration) = serde_json::from_slice::<OpenIdConfiguration>(&body) else {
            return Ok(None);
        };
        let tenant = Url::parse(&configuration.token_endpoint)
            .ok()
            .and_then(|endpoint| {
                endpoint
                    .path_segments()?
                    .next()
                    .filter(|segment| is_guid(segment))
                    .map(Box::from)
            });
        Ok(tenant.map(|value| Detected {
            value,
            probe: Probe::MicrosoftRealm,
            confidence: Confidence::High,
        }))
    }

    pub fn autoconfig(&self, url: &Url, domain: &str) -> Result<Fetched<ClientConfig>, ProbeError> {
        let response = self.get(url)?;
        Ok(self.read(url, response, |body| ClientConfig::parse(body, domain)))
    }

    pub fn autodiscover_v2(&self, url: &Url) -> Result<Fetched<Url>, ProbeError> {
        let response = self.get(url)?;
        Ok(self.read(url, response, |body| {
            autodiscover::v2_pox_url(body, url.scheme())
        }))
    }

    pub fn autodiscover_pox(
        &self,
        url: &Url,
        address: &str,
        domain: &str,
    ) -> Result<Fetched<Pox>, ProbeError> {
        self.core
            .cancel()
            .poll()
            .map_err(|_| ProbeError::Cancelled)?;
        let response = self
            .core
            .agent()
            .post(url.as_str())
            .config()
            .timeout_global(Some(self.deadline))
            .timeout_resolve(Some(PROBE_TIMEOUT))
            .build()
            .header("User-Agent", self.core.user_agent())
            .header("Content-Type", XML_CONTENT_TYPE)
            .send(Pox::request(address).as_bytes())
            .map_err(|error| ProbeError::transport(url.as_str(), TransportError::from(error)))?;
        Ok(self.read(url, response, |body| Pox::parse(body, domain)))
    }

    fn read<T>(
        &self,
        url: &Url,
        mut response: Response<Body>,
        parse: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Fetched<T> {
        let status = response.status();
        if status.is_redirection() {
            let host = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|location| url.join(location).ok())
                .and_then(|location| location.host_str().map(Box::from));
            return Fetched::Redirected(host);
        }
        if !status.is_success() {
            return Fetched::Missing;
        }
        match parse(&self.body(&mut response)) {
            Some(value) => Fetched::Found(value),
            None => Fetched::Missing,
        }
    }

    fn get(&self, url: &Url) -> Result<Response<Body>, ProbeError> {
        self.core
            .cancel()
            .poll()
            .map_err(|_| ProbeError::Cancelled)?;
        self.core
            .agent()
            .get(url.as_str())
            .config()
            .timeout_global(Some(self.deadline))
            .timeout_resolve(Some(PROBE_TIMEOUT))
            .build()
            .header("User-Agent", self.core.user_agent())
            .call()
            .map_err(|error| ProbeError::transport(url.as_str(), TransportError::from(error)))
    }

    fn body(&self, response: &mut Response<Body>) -> Vec<u8> {
        response
            .body_mut()
            .with_config()
            .limit(self.core.max_body())
            .read_to_vec()
            .unwrap_or_default()
    }

    fn prefix(&self, response: &mut Response<Body>) -> Vec<u8> {
        let mut prefix = Vec::new();
        let _ = response
            .body_mut()
            .as_reader()
            .take(self.core.max_body())
            .read_to_end(&mut prefix);
        prefix
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/detect/http/tests.rs"]
mod tests;
