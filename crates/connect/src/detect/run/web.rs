/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::time::Instant;

use smallvec::SmallVec;
use url::Url;
use vandelay_engine::net::http::LoggedUrl;
use vandelay_engine::sync::cancel::Cancelled;

use super::{
    AUTOCONFIG_ADDRESS, AUTOCONFIG_HOST, AUTOCONFIG_PATH, AUTODISCOVER_HOST, AUTODISCOVER_XML,
    Indices, NO_FINGERPRINT, NO_SERVERS, NOT_FOUND, PUBLISHED, Published, Run,
    WELL_KNOWN_AUTOCONFIG, autodiscover_v2_url, host_name, prefixed, push_item,
};
use crate::detect::autoconfig::ClientConfig;
use crate::detect::autodiscover::Pox;
use crate::detect::classify::Hint;
use crate::detect::dns::Srv;
use crate::detect::http::{Fetched, HttpProber, WellKnown};
use crate::detect::report::{DetectedField, Outcome, Query};
use crate::detect::{Confidence, Detected, Probe, ProbeError};

impl Run<'_> {
    pub(super) fn autoconfig(
        &mut self,
        prober: &HttpProber,
        query: &Query,
        domain: &str,
        published: &mut Published,
    ) -> Result<(), Cancelled> {
        let web = self.endpoints.web;
        let provider = web
            .url(&prefixed(AUTOCONFIG_HOST, domain), None)
            .and_then(|base| base.join(AUTOCONFIG_PATH).ok())
            .map(|mut url| {
                if let Query::Address(address) = query {
                    url.query_pairs_mut()
                        .append_pair(AUTOCONFIG_ADDRESS, address.as_str());
                }
                url
            });
        let well_known = web
            .url(domain, None)
            .and_then(|base| base.join(WELL_KNOWN_AUTOCONFIG).ok());
        for url in [provider, well_known].into_iter().flatten() {
            self.cx.cancel.poll()?;
            let started = Instant::now();
            match prober.autoconfig(&url, domain) {
                Ok(Fetched::Found(config)) if !config.is_empty() => {
                    self.publish(config, url.as_str(), started, published);
                    return Ok(());
                }
                Ok(fetched) => {
                    self.record(
                        Probe::Autoconfig,
                        url.as_str(),
                        started,
                        Outcome::missed(&fetched),
                    );
                }
                Err(error) => self.http_failed(Probe::Autoconfig, url.as_str(), started, error)?,
            }
        }
        Ok(())
    }

    fn publish(
        &mut self,
        config: ClientConfig,
        target: &str,
        started: Instant,
        published: &mut Published,
    ) {
        let mut detail = String::new();
        for (name, server) in [("imap", &config.imap), ("managesieve", &config.sieve)] {
            if let Some(server) = server {
                let _ = write!(
                    push_item(&mut detail),
                    "{name} {}:{}",
                    server.host,
                    server.port
                );
            }
        }
        let urls = [
            (DetectedField::JmapSessionUrl, config.jmap),
            (DetectedField::CaldavUrl, config.caldav),
            (DetectedField::CarddavUrl, config.carddav),
        ];
        for url in urls.iter().filter_map(|(_, url)| url.as_ref()) {
            push_item(&mut detail).push_str(url.as_str());
        }
        let index = self.record(
            Probe::Autoconfig,
            target,
            started,
            Outcome::ok_or_absent(&detail, NO_SERVERS),
        );
        published.imap = config.imap.map(|server| (server, index));
        published.sieve = config.sieve.map(|server| (server, index));
        for (field, url) in urls {
            if let Some(url) = url {
                self.field(
                    field,
                    url.as_str().into(),
                    Confidence::Medium,
                    Indices::from_slice(&[index]),
                );
            }
        }
    }

    pub(super) fn autodiscover(
        &mut self,
        prober: &HttpProber,
        query: &Query,
        domain: &str,
        published: &mut Published,
    ) -> Result<(), Cancelled> {
        if published.imap.is_some() {
            self.record(
                Probe::Autodiscover,
                domain,
                Instant::now(),
                Outcome::skipped(PUBLISHED),
            );
            return Ok(());
        }
        let address = query.address();
        let web = self.endpoints.web;
        let service = web.url(&prefixed(AUTODISCOVER_HOST, domain), None);
        let own = web
            .url(domain, None)
            .and_then(|base| base.join(AUTODISCOVER_XML).ok());
        let mut targets: SmallVec<[Url; 2]> = SmallVec::new();
        match service
            .as_ref()
            .and_then(|base| autodiscover_v2_url(base, &address))
        {
            Some(url) => {
                self.cx.cancel.poll()?;
                let started = Instant::now();
                match prober.autodiscover_v2(&url) {
                    Ok(Fetched::Found(pox)) => {
                        self.record(
                            Probe::Autodiscover,
                            url.as_str(),
                            started,
                            Outcome::ok(pox.as_str()),
                        );
                        targets.push(pox);
                    }
                    Ok(fetched) => {
                        self.record(
                            Probe::Autodiscover,
                            url.as_str(),
                            started,
                            Outcome::missed(&fetched),
                        );
                        targets.extend(service.and_then(|base| base.join(AUTODISCOVER_XML).ok()));
                        targets.extend(own);
                    }
                    Err(error) => {
                        self.http_failed(Probe::Autodiscover, url.as_str(), started, error)?;
                        targets.extend(own);
                    }
                }
            }
            None => targets.extend(own),
        }
        for url in targets {
            self.cx.cancel.poll()?;
            let started = Instant::now();
            match prober.autodiscover_pox(&url, &address, domain) {
                Ok(Fetched::Found(pox)) if !pox.is_empty() => {
                    let Pox { imap, ews } = pox;
                    let mut detail = String::new();
                    if let Some(server) = &imap {
                        let _ = write!(
                            push_item(&mut detail),
                            "imap {}:{}",
                            server.host,
                            server.port
                        );
                    }
                    if let Some(ews) = &ews {
                        let _ = write!(push_item(&mut detail), "ews {ews}");
                    }
                    let index = self.record(
                        Probe::Autodiscover,
                        url.as_str(),
                        started,
                        Outcome::ok_or_absent(&detail, NO_SERVERS),
                    );
                    published.imap = imap.map(|server| (server, index));
                    return Ok(());
                }
                Ok(fetched) => {
                    self.record(
                        Probe::Autodiscover,
                        url.as_str(),
                        started,
                        Outcome::missed(&fetched),
                    );
                }
                Err(error) => {
                    self.http_failed(Probe::Autodiscover, url.as_str(), started, error)?
                }
            }
        }
        Ok(())
    }

    pub(super) fn well_known(
        &mut self,
        prober: &HttpProber,
        kind: WellKnown,
        field: DetectedField,
        domain: &str,
        srv: Option<&(Srv, u16)>,
    ) -> Result<(), Cancelled> {
        self.cx.cancel.poll()?;
        let probe = kind.probe();
        let base = match srv {
            Some((record, _)) => self
                .endpoints
                .web
                .url(host_name(&record.target), Some(record.port)),
            None => self.endpoints.web.url(domain, None),
        };
        let Some(base) = base else {
            self.record(probe, domain, Instant::now(), Outcome::failed(NOT_FOUND));
            return Ok(());
        };
        let started = Instant::now();
        match prober.well_known(&base, kind) {
            Ok(Some(Detected {
                value, confidence, ..
            })) => {
                let shown = LoggedUrl(value.as_str()).to_string();
                let index = self.record(probe, base.as_str(), started, Outcome::ok(&shown));
                if self.fields.iter().all(|known| known.field != field) {
                    let evidence = srv
                        .map(|(_, index)| *index)
                        .into_iter()
                        .chain([index])
                        .collect();
                    self.field(field, value.as_str().into(), confidence, evidence);
                }
            }
            Ok(None) => {
                self.record(probe, base.as_str(), started, Outcome::absent(NOT_FOUND));
            }
            Err(error) => self.http_failed(probe, base.as_str(), started, error)?,
        }
        Ok(())
    }

    pub(super) fn fingerprints(
        &mut self,
        prober: &HttpProber,
        host: &str,
    ) -> Result<(), Cancelled> {
        self.cx.cancel.poll()?;
        let Some(base) = self.endpoints.web.url(host, None) else {
            return Ok(());
        };
        let started = Instant::now();
        match prober.fingerprints(&base) {
            Ok(hints) => {
                let mut detail = String::new();
                for hint in &hints {
                    if !detail.is_empty() {
                        detail.push(' ');
                    }
                    detail.push_str(&hint.evidence.detail);
                }
                self.record(
                    Probe::HttpFingerprint,
                    base.as_str(),
                    started,
                    Outcome::ok_or_absent(&detail, NO_FINGERPRINT),
                );
                self.hints.extend(hints);
            }
            Err(error) => {
                self.http_failed(Probe::HttpFingerprint, base.as_str(), started, error)?
            }
        }
        Ok(())
    }

    pub(super) fn microsoft(&mut self, prober: &HttpProber, domain: &str) -> Result<(), Cancelled> {
        let Some(authority) = &self.endpoints.microsoft else {
            return Ok(());
        };
        self.cx.cancel.poll()?;
        let started = Instant::now();
        match prober.microsoft_tenant(authority, domain) {
            Ok(Some(Detected {
                value, confidence, ..
            })) => {
                let index =
                    self.record(Probe::MicrosoftRealm, domain, started, Outcome::ok(&value));
                self.hints.push(Hint::from_tenant(&value));
                self.field(
                    DetectedField::MicrosoftTenant,
                    value,
                    confidence,
                    Indices::from_slice(&[index]),
                );
            }
            Ok(None) => {
                self.record(
                    Probe::MicrosoftRealm,
                    domain,
                    started,
                    Outcome::absent(NOT_FOUND),
                );
            }
            Err(error) => self.http_failed(Probe::MicrosoftRealm, domain, started, error)?,
        }
        Ok(())
    }

    fn http_failed(
        &mut self,
        probe: Probe,
        target: &str,
        started: Instant,
        error: ProbeError,
    ) -> Result<(), Cancelled> {
        if matches!(error, ProbeError::Cancelled) {
            return Err(Cancelled);
        }
        self.record(probe, target, started, Outcome::failed(error.reason()));
        Ok(())
    }
}
