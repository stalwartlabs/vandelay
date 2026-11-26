/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Destination {
    #[serde(rename = "id")]
    pub destination: Box<str>,
    pub host: Box<str>,
    pub tls_server_name: Option<Box<str>>,
    #[serde(default)]
    pub protocols: BTreeMap<Box<str>, Endpoint>,
    pub health: Health,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Health {
    pub state: HealthState,
    pub consecutive_failures: u32,
    #[serde(default)]
    pub failure_sources: u32,
    #[serde(default)]
    pub host_level_failure: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthState {
    Up,
    Degraded,
    Down,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Endpoint {
    pub port: u16,
    pub tls: EndpointTls,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointTls {
    Implicit,
    Starttls,
    Plain,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Resolution {
    pub identifier: Box<str>,
    #[serde(rename = "key")]
    pub normalized: Box<str>,
    pub destination: Option<Box<str>>,
    pub routed_to_default: bool,
    pub(super) store_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmapped {
    Removed,
    Absent,
}

#[derive(Serialize)]
pub(super) struct MappingBody<'a> {
    pub destination: &'a str,
}

#[derive(Serialize)]
pub(super) struct IdentifierBody<'a> {
    pub identifier: &'a str,
}

#[derive(Serialize)]
pub(super) struct DelayBody {
    pub seconds: u32,
}

#[derive(Deserialize)]
pub(super) struct Existed {
    pub existed: bool,
}

#[derive(Deserialize)]
pub(super) struct Kicked {
    pub kicked: u32,
}

#[derive(Deserialize)]
pub(super) struct ErrorReply<'a> {
    #[serde(borrow)]
    error: ErrorDetail<'a>,
}

#[derive(Deserialize)]
struct ErrorDetail<'a> {
    #[serde(borrow)]
    code: Cow<'a, str>,
}

impl ErrorReply<'_> {
    pub(super) fn has_code(body: &[u8], code: &str) -> bool {
        serde_json::from_slice::<ErrorReply<'_>>(body).is_ok_and(|reply| reply.error.code == code)
    }

    pub(super) fn is_reply(body: &[u8]) -> bool {
        serde_json::from_slice::<ErrorReply<'_>>(body).is_ok()
    }
}

impl Destination {
    pub fn endpoint(&self, protocol: &str) -> Option<&Endpoint> {
        self.protocols.get(protocol)
    }

    pub fn is_up(&self) -> bool {
        matches!(self.health.state, HealthState::Up | HealthState::Degraded)
    }
}

impl Resolution {
    pub fn mapped_destination(self) -> Option<Box<str>> {
        self.destination.filter(|_| !self.routed_to_default)
    }
}
