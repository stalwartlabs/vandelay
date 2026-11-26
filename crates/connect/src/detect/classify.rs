/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use memchr::memmem;

use super::{Confidence, Evidence, Probe};
use crate::SystemId;

const SPF_INCLUDE: &str = "include:";
const DOVECOT_GREETING: &str = "Dovecot ready.";
const STALWART_GREETING: &str = "Stalwart IMAP4rev2 at your service.";
const GMAIL_GREETING: &str = "Gimap ready";
const ZIMBRA_MARKER: &str = "Zimbra";
const EXCHANGE_ONLINE_GREETING: &str = "Microsoft Exchange IMAP4 service ready";
const EXCHANGE_ON_PREM_GREETING: &str = "The Microsoft Exchange IMAP4 service is ready";
const STALWART_SIEVE_IMPLEMENTATION: &str = "Stalwart v";
const OWA_VERSION: &str = "x-owa-version";
const WWW_AUTHENTICATE: &str = "www-authenticate";
const MAILCOW_API_TITLE: &str = "title: mailcow API";
const IREDADMIN_LOGIN_FORM: &str = "action=\"/iredadmin/login\"";
const MAILINABOX_BANNER: &str = "Hi, I'm a Mail-in-a-Box";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JmapAccess {
    Advertised,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdReply {
    Nil,
    Fields,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub system: SystemId,
    pub confidence: Confidence,
    pub evidence: Evidence,
}

impl Hint {
    fn new(system: SystemId, confidence: Confidence, probe: Probe, detail: &str) -> Hint {
        Hint {
            system,
            confidence,
            evidence: Evidence::new(probe, detail),
        }
    }

    pub fn from_mx(host: &str) -> Option<Hint> {
        let host = host.strip_suffix('.').unwrap_or(host);
        let mut rest = host;
        loop {
            if let Some(&(system, confidence)) = hashify::map_ignore_case!(rest.as_bytes(), (SystemId, Confidence),
                "mail.protection.outlook.com" => (SystemId::Microsoft365, Confidence::High),
                "smtp.google.com" => (SystemId::Google, Confidence::High),
                "aspmx.l.google.com" => (SystemId::Google, Confidence::High),
                "googlemail.com" => (SystemId::Google, Confidence::High),
            ) {
                return Some(Hint::new(system, confidence, Probe::Mx, host));
            }
            rest = rest.split_once('.')?.1;
        }
    }

    pub fn from_spf(record: &str) -> Option<Hint> {
        record.split_ascii_whitespace().find_map(|term| {
            let (mechanism, domain) = term.split_at_checked(SPF_INCLUDE.len())?;
            if !mechanism.eq_ignore_ascii_case(SPF_INCLUDE) {
                return None;
            }
            let system = hashify::map_ignore_case!(domain.as_bytes(), SystemId,
                "_spf.google.com" => SystemId::Google,
                "spf.protection.outlook.com" => SystemId::Microsoft365,
            )?;
            Some(Hint::new(*system, Confidence::Medium, Probe::Spf, term))
        })
    }

    pub fn from_imap_greeting(text: &str, jmap_access: JmapAccess) -> Option<Hint> {
        let contains = |needle: &str| memmem::find(text.as_bytes(), needle.as_bytes()).is_some();
        let (system, confidence) = if text.ends_with(DOVECOT_GREETING) {
            (SystemId::Dovecot, Confidence::Medium)
        } else if text.ends_with(STALWART_GREETING) && jmap_access == JmapAccess::Absent {
            (SystemId::Stalwart, Confidence::Medium)
        } else if text.starts_with(GMAIL_GREETING) {
            (SystemId::Google, Confidence::High)
        } else if contains(EXCHANGE_ON_PREM_GREETING) {
            (SystemId::ExchangeOnPrem, Confidence::Medium)
        } else if contains(EXCHANGE_ONLINE_GREETING) {
            (SystemId::Microsoft365, Confidence::Medium)
        } else if contains(ZIMBRA_MARKER) {
            (SystemId::Zimbra, Confidence::Medium)
        } else {
            return None;
        };
        Some(Hint::new(system, confidence, Probe::ImapGreeting, text))
    }

    pub fn from_smtp_banner(banner: &str) -> Option<Hint> {
        memmem::find(banner.as_bytes(), MAILINABOX_BANNER.as_bytes()).map(|_| {
            Hint::new(
                SystemId::MailInABox,
                Confidence::High,
                Probe::SmtpGreeting,
                banner,
            )
        })
    }

    pub fn from_tenant(tenant: &str) -> Hint {
        Hint::new(
            SystemId::Microsoft365,
            Confidence::High,
            Probe::MicrosoftRealm,
            tenant,
        )
    }

    pub fn from_sieve(implementation: &str) -> Option<Hint> {
        let system = hashify::map!(implementation.as_bytes(), SystemId,
            "Dovecot Pigeonhole" => SystemId::Dovecot,
            "Stalwart ManageSieve" => SystemId::Stalwart,
        )?;
        Some(Hint::new(
            *system,
            Confidence::Medium,
            Probe::SieveImplementation,
            implementation,
        ))
    }

    pub fn from_jmap_sieve(implementation: &str) -> Option<Hint> {
        implementation
            .starts_with(STALWART_SIEVE_IMPLEMENTATION)
            .then(|| {
                Hint::new(
                    SystemId::Stalwart,
                    Confidence::High,
                    Probe::WellKnownJmap,
                    implementation,
                )
            })
    }
}

impl Evidence {
    pub fn migration_proxy(id: IdReply, jmap_access: JmapAccess) -> Option<Evidence> {
        (id == IdReply::Nil && jmap_access == JmapAccess::Advertised).then(|| {
            Evidence::new(
                Probe::MigrationProxy,
                "IMAP ID answered NIL and JMAPACCESS advertised before login",
            )
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    Realm(&'static str),
    Header(&'static str),
    Body(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    pub path: &'static str,
    pub marker: Marker,
    pub system: SystemId,
    pub confidence: Confidence,
}

pub const FINGERPRINTS: &[Fingerprint] = &[
    Fingerprint {
        path: "/api/openapi.yaml",
        marker: Marker::Body(MAILCOW_API_TITLE),
        system: SystemId::Mailcow,
        confidence: Confidence::High,
    },
    Fingerprint {
        path: "/admin/mail/users",
        marker: Marker::Realm("Mail-in-a-Box Management Server"),
        system: SystemId::MailInABox,
        confidence: Confidence::High,
    },
    Fingerprint {
        path: "/api/v1/",
        marker: Marker::Body("Mailu API"),
        system: SystemId::Mailu,
        confidence: Confidence::High,
    },
    Fingerprint {
        path: "/api/schema-v1/",
        marker: Marker::Body("Modoboa"),
        system: SystemId::Modoboa,
        confidence: Confidence::High,
    },
    Fingerprint {
        path: "/iredadmin/",
        marker: Marker::Body(IREDADMIN_LOGIN_FORM),
        system: SystemId::IRedMail,
        confidence: Confidence::High,
    },
    Fingerprint {
        path: "/owa/",
        marker: Marker::Header(OWA_VERSION),
        system: SystemId::ExchangeOnPrem,
        confidence: Confidence::High,
    },
];

#[derive(Debug, Clone, Copy)]
pub struct HttpResponse<'a> {
    pub status: u16,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
}

impl HttpResponse<'_> {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| *value)
    }
}

impl Fingerprint {
    pub fn matches(&self, response: &HttpResponse<'_>) -> Option<Hint> {
        let found = match self.marker {
            Marker::Realm(realm) => response
                .header(WWW_AUTHENTICATE)
                .is_some_and(|value| memmem::find(value.as_bytes(), realm.as_bytes()).is_some()),
            Marker::Header(name) => response.header(name).is_some(),
            Marker::Body(needle) => memmem::find(response.body, needle.as_bytes()).is_some(),
        };
        found.then(|| {
            Hint::new(
                self.system,
                self.confidence,
                Probe::HttpFingerprint,
                self.path,
            )
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/detect/classify/tests.rs"]
mod tests;
