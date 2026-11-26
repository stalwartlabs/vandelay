/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::time::Instant;

use vandelay_engine::sync::cancel::Cancelled;

use super::{
    Dns, NO_RECORDS, NOT_OFFERED, Run, SOURCE_SERVICES, SPF_PREFIX, TARGET_SERVICES, UNSUPPORTED,
    host_name,
};
use crate::detect::Probe;
use crate::detect::classify::Hint;
use crate::detect::dns::{DnsError, Resolver, Service};
use crate::detect::report::{Outcome, Side};

impl Run<'_> {
    pub(super) fn dns(
        &mut self,
        resolver: &Result<Resolver, DnsError>,
        domain: &str,
        side: Side,
    ) -> Result<Dns, Cancelled> {
        let mut dns = Dns::default();
        let resolver = match resolver {
            Ok(resolver) => resolver,
            Err(DnsError::Unsupported) => {
                self.record(
                    Probe::Mx,
                    domain,
                    Instant::now(),
                    Outcome::skipped(UNSUPPORTED),
                );
                return Ok(dns);
            }
            Err(error) => {
                self.record(Probe::Mx, domain, Instant::now(), Outcome::failed(error));
                return Ok(dns);
            }
        };
        let cancel = self.cx.cancel;
        if side == Side::Source {
            cancel.poll()?;
            let started = Instant::now();
            match resolver.mx(domain, cancel) {
                Ok(records) => {
                    let mut detail = String::new();
                    for record in &records {
                        if !detail.is_empty() {
                            detail.push(' ');
                        }
                        detail.push_str(host_name(&record.exchange));
                    }
                    let index = self.record(
                        Probe::Mx,
                        domain,
                        started,
                        Outcome::ok_or_absent(&detail, NO_RECORDS),
                    );
                    for record in &records {
                        if let Some(hint) = Hint::from_mx(&record.exchange) {
                            dns.cloud = true;
                            self.hints.push(hint);
                        }
                    }
                    dns.mx = records
                        .first()
                        .map(|record| (host_name(&record.exchange).into(), index));
                }
                Err(error) => self.dns_failed(Probe::Mx, domain, started, error)?,
            }
            cancel.poll()?;
            let started = Instant::now();
            match resolver.txt(domain, cancel) {
                Ok(records) => {
                    let spf = records.iter().find(|record| {
                        record
                            .get(..SPF_PREFIX.len())
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SPF_PREFIX))
                    });
                    self.record(
                        Probe::Spf,
                        domain,
                        started,
                        Outcome::ok_or_absent(spf.map_or("", |record| record), NO_RECORDS),
                    );
                    self.hints
                        .extend(spf.and_then(|record| Hint::from_spf(record)));
                }
                Err(error) => self.dns_failed(Probe::Spf, domain, started, error)?,
            }
        }
        let services: &[Service] = match side {
            Side::Source => &SOURCE_SERVICES,
            Side::Target => &TARGET_SERVICES,
        };
        let mut name = String::new();
        for &service in services {
            cancel.poll()?;
            name.clear();
            let _ = write!(name, "{}.{domain}", service.label());
            let started = Instant::now();
            match resolver.srv(service, domain, cancel) {
                Ok(records) => {
                    let offered = records
                        .into_iter()
                        .find(|record| record.port != 0 && !host_name(&record.target).is_empty());
                    let outcome = match &offered {
                        Some(record) => {
                            let mut detail = String::new();
                            let _ = write!(detail, "{}:{}", host_name(&record.target), record.port);
                            Outcome::ok(&detail)
                        }
                        None => Outcome::absent(NOT_OFFERED),
                    };
                    let index = self.record(Probe::Srv, &name, started, outcome);
                    if let (Some(record), Some(slot)) = (offered, dns.slot(service)) {
                        *slot = Some((record, index));
                    }
                }
                Err(error) => self.dns_failed(Probe::Srv, &name, started, error)?,
            }
        }
        Ok(dns)
    }

    fn dns_failed(
        &mut self,
        probe: Probe,
        target: &str,
        started: Instant,
        error: DnsError,
    ) -> Result<(), Cancelled> {
        if matches!(error, DnsError::Cancelled) {
            return Err(Cancelled);
        }
        self.record(probe, target, started, Outcome::failed(error));
        Ok(())
    }
}
