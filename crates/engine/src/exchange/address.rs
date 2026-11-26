/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

const ATEXT_SYMBOLS: &[u8] = b"!#$%&'*+-/=?^_`{|}~";
const ROUTING_PREFIXES: [&str; 2] = ["mailto:", "smtp:"];
const MAX_LOCAL_PART: usize = 64;
const MAX_DOMAIN: usize = 255;
const MAX_LABEL: usize = 63;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpAddress(String);

impl SmtpAddress {
    pub fn parse(raw: &str) -> Option<SmtpAddress> {
        let candidate = SmtpAddress::normalise(raw)?;
        SmtpAddress::is_addr_spec(candidate).then(|| SmtpAddress(candidate.to_owned()))
    }

    pub fn extract(raw: &str) -> Option<SmtpAddress> {
        let candidate = SmtpAddress::normalise(raw)?;
        let (_, domain) = candidate.rsplit_once('@')?;
        (SmtpAddress::is_addr_spec(candidate)
            && psl::suffix(domain.as_bytes()).is_some_and(|s| s.is_known()))
        .then(|| SmtpAddress(candidate.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    fn normalise(raw: &str) -> Option<&str> {
        let mut value = raw.trim();
        if let Some((_, after)) = value.rsplit_once('<')
            && let Some((inner, _)) = after.rsplit_once('>')
        {
            value = inner.trim();
        }
        for prefix in ROUTING_PREFIXES {
            if value.len() > prefix.len()
                && let Some(head) = value.get(..prefix.len())
                && let Some(rest) = value.get(prefix.len()..)
                && head.eq_ignore_ascii_case(prefix)
            {
                value = rest.trim();
            }
        }
        (!value.is_empty()).then_some(value)
    }

    fn is_addr_spec(value: &str) -> bool {
        if !value.is_ascii() || value.starts_with('/') {
            return false;
        }
        let Some((local, domain)) = value.split_once('@') else {
            return false;
        };
        !domain.contains('@') && SmtpAddress::is_local_part(local) && SmtpAddress::is_domain(domain)
    }

    fn is_local_part(local: &str) -> bool {
        if local.is_empty()
            || local.len() > MAX_LOCAL_PART
            || local.starts_with('.')
            || local.ends_with('.')
            || local.contains("..")
        {
            return false;
        }
        local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || ATEXT_SYMBOLS.contains(&b))
    }

    fn is_domain(domain: &str) -> bool {
        if domain.is_empty() || domain.len() > MAX_DOMAIN {
            return false;
        }
        domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= MAX_LABEL
                && !label.starts_with(['-', '_'])
                && !label.ends_with(['-', '_'])
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/exchange/address/tests.rs"]
mod tests;
