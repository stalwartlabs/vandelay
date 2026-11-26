/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::jmap::http::JmapClient;
use crate::jmap::request::URN_STALWART;
use crate::net::encode::{Percent, SafeSet};
use crate::net::http::LoggedUrl;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub api_url: String,
    pub upload_url: String,
    pub download_url: String,
    pub capabilities: IndexMap<String, Value>,
    pub accounts: IndexMap<String, Account>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub name: String,
    #[serde(default)]
    pub account_capabilities: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub max_objects_in_get: u64,
    pub max_objects_in_set: u64,
    pub max_calls_in_request: u64,
    pub max_concurrent_requests: u64,
    pub max_concurrent_upload: u64,
    pub max_size_request: u64,
    pub max_size_upload: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Api,
    Upload,
}

impl Limits {
    pub(crate) fn objects_per_set(&self) -> usize {
        usize::try_from(self.max_objects_in_set.max(1)).unwrap_or(usize::MAX)
    }

    pub fn workers(&self, requested: usize, lane: Lane) -> usize {
        let server_cap = match lane {
            Lane::Api => self.max_concurrent_requests,
            Lane::Upload => self.max_concurrent_upload,
        };
        requested.clamp(1, usize::try_from(server_cap.max(1)).unwrap_or(usize::MAX))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SessionUrl<'a>(pub &'a str);

impl<'a> SessionUrl<'a> {
    fn split_scheme(self) -> Option<(&'a str, &'a str)> {
        let (scheme, rest) = self.0.split_once(':')?;
        let (first, tail) = scheme.as_bytes().split_first()?;
        (first.is_ascii_alphabetic()
            && tail
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
        .then_some((scheme, rest))
    }

    pub fn resolve(self, reference: &str) -> String {
        let base = self.0;
        if reference.is_empty() {
            return base.to_owned();
        }
        if SessionUrl(reference).split_scheme().is_some() {
            return reference.to_owned();
        }
        let Some((scheme, after_scheme)) = self.split_scheme() else {
            return reference.to_owned();
        };
        let Some(authority_and_path) = after_scheme.strip_prefix("//") else {
            return reference.to_owned();
        };
        let mut out = String::with_capacity(scheme.len() + 3 + base.len() + reference.len());
        out.push_str(scheme);
        out.push_str("://");
        if let Some(rest) = reference.strip_prefix("//") {
            out.push_str(rest);
            return out;
        }
        let authority = authority_and_path
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default();
        out.push_str(authority);
        if reference.starts_with('/') {
            out.push_str(reference);
            return out;
        }
        let path = authority_and_path
            .strip_prefix(authority)
            .unwrap_or_default()
            .split(['?', '#'])
            .next()
            .unwrap_or_default();
        if let Some((dir, _)) = path.rsplit_once('/') {
            out.push_str(dir);
        }
        out.push('/');
        out.push_str(reference);
        out
    }

    pub fn archived(self) -> Cow<'a, str> {
        let bare = self.0.split(['?', '#']).next().unwrap_or_default();
        let Some((scheme, authority_and_path)) = SessionUrl(bare)
            .split_scheme()
            .and_then(|(scheme, rest)| Some((scheme, rest.strip_prefix("//")?)))
        else {
            return Cow::Borrowed(bare);
        };
        let authority = authority_and_path.split('/').next().unwrap_or_default();
        let path = authority_and_path
            .strip_prefix(authority)
            .unwrap_or_default();
        let Some((_, host)) = authority.rsplit_once('@') else {
            return Cow::Borrowed(bare);
        };
        let mut out = String::with_capacity(scheme.len() + 3 + host.len() + path.len());
        out.push_str(scheme);
        out.push_str("://");
        out.push_str(host);
        out.push_str(path);
        Cow::Owned(out)
    }

    pub fn origin(self) -> Option<String> {
        let origin = Url::parse(self.0).ok()?.origin();
        origin.is_tuple().then(|| origin.ascii_serialization())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginMismatch {
    pub fields: Vec<&'static str>,
    pub session_origin: String,
    pub connect_origin: String,
}

impl fmt::Display for OriginMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("session advertises ")?;
        for (index, field) in self.fields.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            f.write_str(field)?;
        }
        write!(
            f,
            " on {} (connected to {}); vandelay must use the advertised URL. \
             If this is wrong, fix the server's advertised HTTP URL setting.",
            self.session_origin, self.connect_origin
        )
    }
}

impl Session {
    fn parse(body: &str) -> Option<Session> {
        let value: Value = serde_json::from_str(body).ok()?;
        let has_shape = value.get("apiUrl").is_some()
            && value.get("accounts").is_some()
            && value.get("capabilities").is_some();
        if !has_shape {
            return None;
        }
        serde_json::from_value(value).ok()
    }

    fn well_known_url(base: &str) -> String {
        let trimmed = base.trim_end_matches('/');
        format!("{trimmed}/.well-known/jmap")
    }

    pub fn discover(client: &JmapClient, url: &str) -> Result<Session, JmapError> {
        match client.get(url) {
            Ok(direct) => {
                if let Some(session) = Session::parse(&direct) {
                    return session.rebased_on(url).ensure_authenticated();
                }
            }
            Err(e @ (JmapError::Auth(_) | JmapError::HeaderCredential(_))) => return Err(e),
            Err(_) => {}
        }
        let well_known = Session::well_known_url(url);
        match client.get(&well_known) {
            Ok(body) => {
                if let Some(session) = Session::parse(&body) {
                    return session.rebased_on(&well_known).ensure_authenticated();
                }
                Err(JmapError::Connect(format!(
                    "no JMAP Session object at {} or {}",
                    LoggedUrl(url),
                    LoggedUrl(&well_known)
                )))
            }
            Err(e @ (JmapError::Auth(_) | JmapError::HeaderCredential(_))) => Err(e),
            Err(e) => Err(JmapError::Connect(format!(
                "session discovery failed: no Session at {}; {}: {e}",
                LoggedUrl(url),
                LoggedUrl(&well_known)
            ))),
        }
    }

    fn rebased_on(mut self, session_resource_url: &str) -> Session {
        self.api_url = SessionUrl(session_resource_url).resolve(&self.api_url);
        self.upload_url = SessionUrl(session_resource_url).resolve(&self.upload_url);
        self.download_url = SessionUrl(session_resource_url).resolve(&self.download_url);
        self
    }

    pub fn origin_mismatches(&self, connect_url: &str) -> Vec<OriginMismatch> {
        let Some(connect_origin) = SessionUrl(connect_url).origin() else {
            return Vec::new();
        };
        let mut mismatches: Vec<OriginMismatch> = Vec::new();
        for (field, value) in [
            ("apiUrl", &self.api_url),
            ("uploadUrl", &self.upload_url),
            ("downloadUrl", &self.download_url),
        ] {
            let Some(session_origin) = SessionUrl(value).origin() else {
                continue;
            };
            if session_origin == connect_origin {
                continue;
            }
            match mismatches
                .iter_mut()
                .find(|m| m.session_origin == session_origin)
            {
                Some(existing) => existing.fields.push(field),
                None => mismatches.push(OriginMismatch {
                    fields: vec![field],
                    session_origin,
                    connect_origin: connect_origin.clone(),
                }),
            }
        }
        mismatches
    }

    fn ensure_authenticated(self) -> Result<Session, JmapError> {
        if self.accounts.is_empty() {
            return Err(JmapError::Auth(
                "session enumerates no accounts (anonymous session: authentication failed)"
                    .to_owned(),
            ));
        }
        Ok(self)
    }

    pub fn core_limits(&self) -> Result<Limits, Error> {
        let core = self
            .capabilities
            .get("urn:ietf:params:jmap:core")
            .ok_or_else(|| {
                Error::Connection("session has no urn:ietf:params:jmap:core capability".to_owned())
            })?;
        serde_json::from_value(core.clone())
            .map_err(|e| Error::Connection(format!("session core capability is malformed: {e}")))
    }

    pub fn is_stalwart(&self) -> bool {
        self.capabilities.contains_key(URN_STALWART)
            || self
                .accounts
                .values()
                .any(|account| account.account_capabilities.contains_key(URN_STALWART))
    }

    pub fn account(&self, account_id: &str) -> Option<&Account> {
        self.accounts.get(account_id)
    }

    pub fn account_capabilities(&self, account_id: &str) -> Option<&IndexMap<String, Value>> {
        self.accounts
            .get(account_id)
            .map(|a| &a.account_capabilities)
    }

    pub fn supports(&self, account_id: &str, capability_urn: &str) -> bool {
        self.account_capabilities(account_id)
            .map(|caps| caps.contains_key(capability_urn))
            .unwrap_or(false)
    }

    pub fn may_support(&self, account_id: &str, capability_urn: &str) -> bool {
        match self.account_capabilities(account_id) {
            Some(caps) => caps.contains_key(capability_urn),
            None => self.capabilities.contains_key(capability_urn),
        }
    }

    pub fn upload_url_for(&self, account_id: &str) -> String {
        self.upload_url.replace(
            "{accountId}",
            &Percent::encode(account_id, SafeSet::Unreserved),
        )
    }

    pub fn download_url_for(
        &self,
        account_id: &str,
        blob_id: &str,
        type_hint: &str,
        name: &str,
    ) -> String {
        self.download_url
            .replace(
                "{accountId}",
                &Percent::encode(account_id, SafeSet::Unreserved),
            )
            .replace("{blobId}", &Percent::encode(blob_id, SafeSet::Unreserved))
            .replace("{type}", &Percent::encode(type_hint, SafeSet::Unreserved))
            .replace("{name}", &Percent::encode(name, SafeSet::Unreserved))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/jmap/session/tests.rs"]
mod tests;
