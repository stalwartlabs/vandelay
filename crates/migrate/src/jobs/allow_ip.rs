/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io;
use std::net::{IpAddr, Ipv4Addr};

use time::{Duration, OffsetDateTime};
use vandelay_engine::error::Error;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::net::stream::Connector;
use vandelay_stalwart::client::XClient;
use vandelay_stalwart::provision::allow_ip::{AllowError, Allowed, Extended};
use vandelay_stalwart::wire::allowed_ip::AllowedIp;

use crate::runner::JobCtx;
use crate::scheduler::{HeldIp, IpAudit, IpOutcome, project_id};

const EXTEND_EVERY: Duration = Duration::days(1);
const ADDRESS_UNKNOWN: &str = "unknown address";
const CGNAT_FIRST: u8 = 100;
const CGNAT_MASK: u8 = 0xc0;
const CGNAT_SECOND: u8 = 64;
const UNIQUE_LOCAL_MASK: u16 = 0xfe00;
const UNIQUE_LOCAL: u16 = 0xfc00;
const LINK_LOCAL_MASK: u16 = 0xffc0;
const LINK_LOCAL: u16 = 0xfe80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Route {
    local: IpAddr,
    peer: IpAddr,
}

impl Route {
    fn translated(self) -> bool {
        !Route::global(self.local) && Route::global(self.peer)
    }

    fn global(address: IpAddr) -> bool {
        match address {
            IpAddr::V4(v4) => Route::global_v4(v4),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Route::global_v4(v4),
                None => {
                    let [first, ..] = v6.segments();
                    !(v6.is_loopback()
                        || v6.is_unspecified()
                        || first & UNIQUE_LOCAL_MASK == UNIQUE_LOCAL
                        || first & LINK_LOCAL_MASK == LINK_LOCAL)
                }
            },
        }
    }

    fn global_v4(v4: Ipv4Addr) -> bool {
        let [first, second, ..] = v4.octets();
        !(v4.is_private()
            || v4.is_loopback()
            || v4.is_link_local()
            || v4.is_unspecified()
            || v4.is_broadcast()
            || (first == CGNAT_FIRST && second & CGNAT_MASK == CGNAT_SECOND))
    }
}

impl JobCtx {
    pub(super) fn allow_vandelay_ip(&self, client: &XClient) -> Result<(), Error> {
        if !self.allows_ip() {
            return Ok(());
        }
        let now = OffsetDateTime::now_utc();
        let claimed = self.claim_due_ips(now)?;
        self.extend_claimed(client, claimed, now)?;
        let route = match self.vandelay_route() {
            Ok(route) => route,
            Err(error) => {
                let error = error.to_string();
                self.logger().warn(format_args!(
                    "vandelay could not find the address Stalwart sees for it, so it is not added to Stalwart's allowed IPs: {error}"
                ));
                self.state.write(move |tx| {
                    IpAudit {
                        outcome: IpOutcome::Failed,
                        id: None,
                        error: Some(&error),
                    }
                    .append(tx, ADDRESS_UNKNOWN, now)
                })?;
                return Ok(());
            }
        };
        let address = route.local;
        if address.is_loopback() {
            self.logger().info(format_args!(
                "vandelay reaches Stalwart over loopback ({address}), so no allowed IP entry is added"
            ));
            return Ok(());
        }
        if route.translated() {
            self.logger().info(format_args!(
                "vandelay reaches Stalwart ({}) from the private address {address}, so Stalwart sees another address (NAT, a proxy or a container network) and no allowed IP entry is added; to lift Stalwart's rate limits for the migration, add the address Stalwart sees for this host to its allowed IPs by hand",
                route.peer
            ));
            return Ok(());
        }
        let text = address.to_string();
        let (text, held, project_id) = self.state.write(move |tx| {
            let held = HeldIp::holds(tx, &text)?;
            Ok((text, held, project_id(tx)?))
        })?;
        if held {
            return Ok(());
        }
        let until = AllowedIp::expiry(now);
        let (outcome, id, error) = match client.allow_ip(address, &project_id, now) {
            Ok(Allowed::Created(id)) => {
                self.logger().info(format_args!(
                    "added {text} to Stalwart's allowed IPs (entry {}); vandelay extends it daily and removes it at Finish",
                    id.0
                ));
                (IpOutcome::Added, Some(id), None)
            }
            Ok(Allowed::Foreign(owner)) => {
                self.logger().info(format_args!(
                    "an allowed IP entry for {text} that vandelay did not record is already on Stalwart (set by someone else, or created by vandelay in a request whose answer was lost); vandelay leaves it alone, does not extend it and removes nothing at Finish"
                ));
                (IpOutcome::Foreign, owner, None)
            }
            Err(AllowError::ReloadPending { id, error }) => {
                let error = error.to_string();
                self.logger().warn(format_args!(
                    "added {text} to Stalwart's allowed IPs (entry {}), but Stalwart did not reload its settings, so the entry takes effect at its next reload: {error}",
                    id.0
                ));
                (IpOutcome::Added, Some(id), Some(error))
            }
            Err(AllowError::Stalwart(error)) => {
                self.cancel.check()?;
                let error = error.to_string();
                self.logger().warn(format_args!(
                    "vandelay could not add {text} to Stalwart's allowed IPs; the migration goes on without it: {error}"
                ));
                (IpOutcome::Failed, None, Some(error))
            }
        };
        self.state.write(move |tx| {
            if outcome == IpOutcome::Added
                && let Some(id) = &id
            {
                HeldIp::record(tx, &id.0, &text, until, now)?;
            }
            IpAudit {
                outcome,
                id: id.as_ref().map(|id| id.0.as_str()),
                error: error.as_deref(),
            }
            .append(tx, &text, now)
        })?;
        Ok(())
    }

    pub(crate) fn keep_vandelay_ip(&self) -> Result<(), Error> {
        if !self.allows_ip() {
            return Ok(());
        }
        let now = OffsetDateTime::now_utc();
        let claimed = self.claim_due_ips(now)?;
        if claimed.is_empty() {
            return Ok(());
        }
        match self.stalwart_client() {
            Ok(client) => self.extend_claimed(&client, claimed, now),
            Err(error) => {
                let error = error.to_string();
                self.logger().warn(format_args!(
                    "vandelay could not extend its allowed IP entry on Stalwart: {error}"
                ));
                self.release_claims(claimed)?;
                self.cancel.check()
            }
        }
    }

    fn release_claims(&self, claimed: Vec<HeldIp>) -> Result<(), Error> {
        Ok(self.state.write(move |tx| {
            for held in &claimed {
                held.release(tx)?;
            }
            Ok(())
        })?)
    }

    fn allows_ip(&self) -> bool {
        self.plan
            .target
            .as_ref()
            .is_some_and(|target| target.allow_ip)
    }

    fn claim_due_ips(&self, now: OffsetDateTime) -> Result<Vec<HeldIp>, Error> {
        let due = AllowedIp::expiry(now - EXTEND_EVERY);
        let until = AllowedIp::expiry(now);
        Ok(self
            .state
            .write(move |tx| HeldIp::claim_due(tx, due, until))?)
    }

    fn extend_claimed(
        &self,
        client: &XClient,
        claimed: Vec<HeldIp>,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let mut claimed = claimed.into_iter();
        while let Some(held) = claimed.next() {
            let (outcome, error) = match client.extend_ip(&held.target_id, now) {
                Ok(Extended::Now) => (IpOutcome::Extended, None),
                Ok(Extended::Gone) => {
                    self.logger().info(format_args!(
                        "allowed IP entry {} for {} is no longer on Stalwart; the next Provision adds it again",
                        held.target_id.0,
                        held.object()
                    ));
                    (IpOutcome::Gone, None)
                }
                Err(AllowError::ReloadPending { error, .. }) => {
                    let error = error.to_string();
                    self.logger().warn(format_args!(
                        "extended allowed IP entry {} for {}, but Stalwart did not reload its settings: {error}",
                        held.target_id.0,
                        held.object()
                    ));
                    (IpOutcome::Extended, Some(error))
                }
                Err(AllowError::Stalwart(error)) => {
                    let error = error.to_string();
                    self.logger().warn(format_args!(
                        "vandelay could not extend allowed IP entry {} for {} on Stalwart: {error}",
                        held.target_id.0,
                        held.object()
                    ));
                    (IpOutcome::Failed, Some(error))
                }
            };
            self.state.write(move |tx| {
                match outcome {
                    IpOutcome::Gone => held.gone(tx, now)?,
                    IpOutcome::Failed => held.release(tx)?,
                    IpOutcome::Added | IpOutcome::Extended | IpOutcome::Foreign => {}
                }
                IpAudit {
                    outcome,
                    id: Some(&held.target_id.0),
                    error: error.as_deref(),
                }
                .append(tx, held.object(), now)
            })?;
            if let Err(error) = self.cancel.check() {
                self.release_claims(claimed.collect())?;
                return Err(error);
            }
        }
        Ok(())
    }

    fn vandelay_route(&self) -> io::Result<Route> {
        #[cfg(vandelay_tests)]
        if let Some((local, peer)) = self.allow_route {
            return Ok(Route { local, peer });
        }
        let url = self
            .plan
            .target
            .as_ref()
            .map(|target| &target.url)
            .ok_or_else(|| io::Error::other("the plan has no target"))?;
        let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the target URL has no host",
            ));
        };
        let limit = RetryPolicy::new(self.plan.advanced.max_retries).io_timeout;
        let stream = Connector::connect_within(TlsPolicy::bare_host(host), port, limit)?;
        Ok(Route {
            local: stream.local_addr()?.ip(),
            peer: stream.peer_addr()?.ip(),
        })
    }
}
