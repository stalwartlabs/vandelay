/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use url::Url;
use vandelay_connect::identity::Identity;
use vandelay_engine::net::http::TlsPolicy;

use super::target::TlsTrust;
use super::value::{HostPort, Retired};
use super::{PlanIssue, SecretRef};
use crate::proxy::{Destination, EndpointTls};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Internal {
    pub address: HostPort,
    pub tls: Option<EndpointTls>,
    pub server_name: Option<Box<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyPlan {
    pub admin_url: Url,
    pub token: SecretRef,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
    pub old_destination: Box<str>,
    pub new_destination: Box<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_internal: Option<HostPort>,
    #[serde(default, skip_serializing)]
    pub target_internal: Retired,
}

impl ProxyPlan {
    pub const TARGET_INTERNAL_RETIRED: &str = "proxy.target_internal is not read and is dropped when the plan is next saved; remove it from plan.toml";

    pub(crate) fn identity(&self) -> Box<str> {
        Identity::default()
            .base_url("admin_url", &self.admin_url)
            .text("old_destination", &self.old_destination)
            .text("new_destination", &self.new_destination)
            .finish()
    }

    pub fn tls_policy(&self) -> Result<TlsPolicy, PlanIssue> {
        self.tls.policy_for(&self.admin_url, "proxy.tls")
    }

    pub fn internal_source(
        &self,
        protocol: &str,
        destinations: &[Destination],
    ) -> Option<Internal> {
        if let Some(address) = &self.source_internal {
            return Some(Internal {
                address: address.clone(),
                tls: None,
                server_name: None,
            });
        }
        let destination = destinations
            .iter()
            .find(|destination| destination.destination == self.old_destination)?;
        let endpoint = destination.protocols.get(protocol)?;
        Some(Internal {
            address: HostPort::new(&destination.host, endpoint.port).ok()?,
            tls: Some(endpoint.tls),
            server_name: destination.tls_server_name.clone(),
        })
    }
}
