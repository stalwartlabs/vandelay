/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::str;

use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

use crate::dovecot::opendkim::{self, OpendkimError};
use crate::model::{DkimKey, RawHash};

pub const DKIM_ATTRS: &[&str] = &["DKIMSelector", "DKIMKey"];
const NAME: &[u8] = b"# name ";
const PASSWORD: &[u8] = b"userPassword: ";
const SELECTOR: &str = "DKIMSelector: ";
const PRIVATE_KEY: &str = "DKIMKey: ";
const ATTRIBUTE: &str = ": ";

#[derive(Debug, PartialEq, Eq)]
pub enum HashEntry {
    Hash(RawHash),
    Ambiguous,
}

pub struct Hashes(Vec<(EmailAddress, HashEntry)>);

struct Block<'a> {
    address: Option<EmailAddress>,
    hashes: u32,
    hash: &'a [u8],
}

#[derive(Debug, thiserror::Error)]
pub enum DkimEntryError {
    #[error("DKIMSelector is set without DKIMKey")]
    NoKey { selector: Box<str> },
    #[error("DKIMKey is set without DKIMSelector")]
    NoSelector,
    #[error("{error}")]
    Key {
        selector: Box<str>,
        error: OpendkimError,
    },
    #[error(transparent)]
    Output(OpendkimError),
}

impl Hashes {
    pub fn parse(output: &[u8], domain: &DomainName) -> Hashes {
        let mut blocks: Vec<Block<'_>> = Vec::new();
        for line in output.split(|byte| *byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Some(name) = line.strip_prefix(NAME) {
                blocks.push(Block {
                    address: str::from_utf8(name)
                        .ok()
                        .and_then(|name| EmailAddress::parse(name.trim()).ok())
                        .filter(|address| address.domain() == domain),
                    hashes: 0,
                    hash: &[],
                });
            } else if let Some(hash) = line.strip_prefix(PASSWORD)
                && let Some(block) = blocks.last_mut()
            {
                block.hashes = block.hashes.saturating_add(1);
                block.hash = hash.trim_ascii();
            }
        }
        let mut named: Vec<(EmailAddress, u32, &[u8])> = blocks
            .into_iter()
            .filter_map(|block| {
                block
                    .address
                    .map(|address| (address, block.hashes, block.hash))
            })
            .collect();
        named.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Hashes(
            named
                .chunk_by(|a, b| a.0 == b.0)
                .filter_map(|group| match group {
                    [] | [(_, 0, _) | (_, 1, [])] => None,
                    [(address, 1, hash)] => {
                        Some((address.clone(), HashEntry::Hash(RawHash::new(hash))))
                    }
                    [(address, ..), ..] => Some((address.clone(), HashEntry::Ambiguous)),
                })
                .collect(),
        )
    }

    pub fn get(&self, address: &EmailAddress) -> Option<&HashEntry> {
        self.0
            .binary_search_by(|(known, _)| known.cmp(address))
            .ok()
            .and_then(|at| self.0.get(at))
            .map(|(_, entry)| entry)
    }
}

pub fn dkim_key(output: &[u8]) -> Result<Option<DkimKey>, DkimEntryError> {
    let text =
        str::from_utf8(output).map_err(|_| DkimEntryError::Output(OpendkimError::KeyFormat))?;
    let mut selector = None;
    let mut pem: Option<Zeroizing<String>> = None;
    let mut in_key = false;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix(SELECTOR) {
            selector = Some(value.trim());
            in_key = false;
        } else if let Some(value) = line.strip_prefix(PRIVATE_KEY) {
            let mut key = Zeroizing::new(String::with_capacity(output.len()));
            key.push_str(value.trim());
            pem = Some(key);
            in_key = true;
        } else if in_key && !line.trim().is_empty() && !is_attribute(line) {
            if let Some(key) = pem.as_mut() {
                key.push('\n');
                key.push_str(line.trim());
            }
        } else {
            in_key = false;
        }
    }
    let selector = selector.filter(|selector| !selector.is_empty());
    let pem = pem.filter(|pem| !pem.is_empty());
    let (selector, pem) = match (selector, pem) {
        (None, None) => return Ok(None),
        (Some(selector), None) => {
            return Err(DkimEntryError::NoKey {
                selector: selector.into(),
            });
        }
        (None, Some(_)) => return Err(DkimEntryError::NoSelector),
        (Some(selector), Some(pem)) => (selector, pem),
    };
    let (algorithm, private_key) =
        opendkim::private_key(pem.as_bytes()).map_err(|error| DkimEntryError::Key {
            selector: selector.into(),
            error,
        })?;
    Ok(Some(DkimKey {
        selector: selector.into(),
        algorithm,
        private_key,
    }))
}

impl DkimEntryError {
    pub fn selector(&self) -> Option<&str> {
        match self {
            DkimEntryError::NoKey { selector } | DkimEntryError::Key { selector, .. } => {
                Some(selector)
            }
            DkimEntryError::NoSelector | DkimEntryError::Output(_) => None,
        }
    }
}

fn is_attribute(line: &str) -> bool {
    line.starts_with('#')
        || line.split_once(ATTRIBUTE).is_some_and(|(name, _)| {
            name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                && name.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/zimbra/hashes/tests.rs"]
mod tests;
