/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::{Path, PathBuf};

use memchr::memchr;
use vandelay_stalwart::provision::desired::DomainName;
use vandelay_stalwart::wire::dkim::{DkimAlgorithm, PrivateKeyPem};

use super::lines;

pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_KEY_BYTES: usize = 64 * 1024;
const COMMENT: u8 = b'#';
const SIGNING_DOMAIN: &str = "%";
const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_DASHES: &str = "-----";
const PKCS8_ED25519: [&str; 2] = ["MC4CAQAwBQYDK2Vw", "MFECAQEwBQYDK2Vw"];
const PKCS8_RSA_OID: &str = "ADANBgkqhkiG9w0BAQEFAA";
const PKCS8_RSA_OID_AT: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpendkimError {
    #[error("more than {MAX_ENTRIES} entries")]
    TooManyEntries,
    #[error("line {line}: the entry is not UTF-8")]
    NotUtf8 { line: u64 },
    #[error("line {line}: expected `name domain:selector:keypath`")]
    Malformed { line: u64 },
    #[error("line {line}: {domain:?} is not a valid domain name")]
    Domain { line: u64, domain: Box<str> },
    #[error("line {line}: {selector}._domainkey.{domain} is listed more than once")]
    Duplicate {
        line: u64,
        domain: DomainName,
        selector: Box<str>,
    },
    #[error("the key is larger than {MAX_KEY_BYTES} bytes")]
    KeyTooLarge,
    #[error("not an RSA or Ed25519 private key in PEM form")]
    KeyFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    File(PathBuf),
    Inline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEntry {
    pub line: u64,
    pub domain: DomainName,
    pub selector: Box<str>,
    pub key: KeySource,
}

#[derive(Debug, Default)]
pub struct KeyTable {
    entries: Vec<KeyEntry>,
    skipped: Vec<u64>,
}

enum Row {
    Blank,
    SigningDomain,
    Entry(KeyEntry),
}

impl KeyTable {
    pub fn parse(data: &[u8]) -> Result<KeyTable, OpendkimError> {
        let mut entries = Vec::new();
        let mut skipped = Vec::new();
        for (line, bytes) in lines(data) {
            let entry = match KeyEntry::parse(line, bytes)? {
                Row::Blank => continue,
                Row::SigningDomain => {
                    skipped.push(line);
                    continue;
                }
                Row::Entry(entry) => entry,
            };
            if entries.len() == MAX_ENTRIES {
                return Err(OpendkimError::TooManyEntries);
            }
            entries.push(entry);
        }
        entries.sort_unstable_by(|a, b| {
            (&a.domain, &a.selector, a.line).cmp(&(&b.domain, &b.selector, b.line))
        });
        if let Some([_, second]) = entries
            .windows(2)
            .find(|pair| matches!(pair, [a, b] if a.domain == b.domain && a.selector == b.selector))
        {
            return Err(OpendkimError::Duplicate {
                line: second.line,
                domain: second.domain.clone(),
                selector: second.selector.clone(),
            });
        }
        Ok(KeyTable { entries, skipped })
    }

    pub fn of_domain<'t>(&'t self, domain: &DomainName) -> &'t [KeyEntry] {
        let start = self.entries.partition_point(|entry| entry.domain < *domain);
        let rest = self.entries.get(start..).unwrap_or_default();
        let len = rest.partition_point(|entry| entry.domain == *domain);
        rest.get(..len).unwrap_or_default()
    }

    pub fn signing<'t>(&'t self, domain: &DomainName) -> Option<&'t KeyEntry> {
        match self.of_domain(domain) {
            [entry] => Some(entry),
            _ => None,
        }
    }

    pub fn signers(&self) -> impl Iterator<Item = &KeyEntry> {
        self.entries
            .chunk_by(|a, b| a.domain == b.domain)
            .filter_map(|entries| match entries {
                [entry] => Some(entry),
                _ => None,
            })
    }

    pub fn ambiguous(&self) -> impl Iterator<Item = &[KeyEntry]> {
        self.entries
            .chunk_by(|a, b| a.domain == b.domain)
            .filter(|entries| entries.len() > 1)
    }

    pub fn skipped(&self) -> &[u64] {
        &self.skipped
    }

    pub fn selectors<'t>(&'t self, domain: &DomainName) -> impl Iterator<Item = &'t str> {
        self.of_domain(domain).iter().map(|entry| &*entry.selector)
    }
}

impl KeyEntry {
    fn parse(line: u64, bytes: &[u8]) -> Result<Row, OpendkimError> {
        let bytes =
            memchr(COMMENT, bytes).map_or(bytes, |end| bytes.get(..end).unwrap_or_default());
        let text = str::from_utf8(bytes).map_err(|_| OpendkimError::NotUtf8 { line })?;
        let text = text.trim();
        if text.is_empty() {
            return Ok(Row::Blank);
        }
        let malformed = || OpendkimError::Malformed { line };
        let (_, value) = text
            .split_once(|c: char| c.is_ascii_whitespace())
            .ok_or_else(malformed)?;
        let mut parts = value.trim_start().splitn(3, ':');
        let (Some(domain), Some(selector), Some(key)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(malformed());
        };
        if domain == SIGNING_DOMAIN {
            return Ok(Row::SigningDomain);
        }
        if selector.is_empty() || key.is_empty() {
            return Err(malformed());
        }
        let domain = DomainName::parse(domain).map_err(|_| OpendkimError::Domain {
            line,
            domain: domain.into(),
        })?;
        let key = match Path::new(key) {
            path if path.is_absolute() => KeySource::File(path.to_path_buf()),
            _ => KeySource::Inline,
        };
        Ok(Row::Entry(KeyEntry {
            line,
            domain,
            selector: selector.into(),
            key,
        }))
    }
}

pub fn private_key(pem: &[u8]) -> Result<(DkimAlgorithm, PrivateKeyPem), OpendkimError> {
    if pem.len() > MAX_KEY_BYTES {
        return Err(OpendkimError::KeyTooLarge);
    }
    let text = str::from_utf8(pem).map_err(|_| OpendkimError::KeyFormat)?;
    let mut rest = text
        .lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty());
    let label = rest
        .next()
        .and_then(|line| line.strip_prefix(PEM_BEGIN))
        .and_then(|line| line.strip_suffix(PEM_DASHES))
        .ok_or(OpendkimError::KeyFormat)?;
    let algorithm = hashify::fnc_map!(label.as_bytes(),
        "RSA PRIVATE KEY" => Some(DkimAlgorithm::Dkim1RsaSha256),
        "PRIVATE KEY" => rest.next().and_then(pkcs8_algorithm),
        _ => None
    )
    .ok_or(OpendkimError::KeyFormat)?;
    Ok((algorithm, PrivateKeyPem::from(text.trim())))
}

fn pkcs8_algorithm(body: &str) -> Option<DkimAlgorithm> {
    if PKCS8_ED25519.iter().any(|prefix| body.starts_with(prefix)) {
        return Some(DkimAlgorithm::Dkim1Ed25519Sha256);
    }
    body.get(PKCS8_RSA_OID_AT..)
        .filter(|tail| tail.starts_with(PKCS8_RSA_OID))
        .map(|_| DkimAlgorithm::Dkim1RsaSha256)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dovecot/opendkim/tests.rs"]
mod tests;
