/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use crate::imap::client::{Capability, ImapClient};
use crate::imap::command::Command;
use crate::imap::error::ImapError;
use crate::imap::response::{Untagged, Value};

pub struct UidSearch;

#[derive(Debug, Clone, Copy, Default)]
pub struct MessageCount {
    exists: Option<u32>,
    expunged: u32,
}

impl MessageCount {
    pub fn observe(&mut self, untagged: &[Untagged]) {
        for u in untagged {
            match u {
                Untagged::Exists(n) => {
                    self.exists = Some(*n);
                    self.expunged = 0;
                }
                Untagged::Expunge(_) => self.expunged = self.expunged.saturating_add(1),
                _ => {}
            }
        }
    }

    pub fn short_of(&self, listed: usize) -> Option<Shortfall> {
        let Some(exists) = self.exists else {
            return Some(Shortfall {
                listed,
                expected: None,
            });
        };
        let expected = exists.saturating_sub(self.expunged);
        u32::try_from(listed)
            .is_ok_and(|listed| listed < expected)
            .then_some(Shortfall {
                listed,
                expected: Some(expected),
            })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Shortfall {
    listed: usize,
    expected: Option<u32>,
}

impl fmt::Display for Shortfall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.expected {
            Some(expected) => write!(f, "{} of {expected} messages listed", self.listed),
            None => write!(
                f,
                "{} messages listed and no EXISTS to check them against",
                self.listed
            ),
        }
    }
}

impl UidSearch {
    pub fn all(client: &mut ImapClient, count: &mut MessageCount) -> Result<Vec<u32>, ImapError> {
        if client.has(Capability::Esearch) {
            match client.run_collect(&Command::UidSearchEsearchAll) {
                Ok(resp) => {
                    count.observe(&resp.untagged);
                    if let Some(all) = resp.untagged.into_iter().find_map(|u| match u {
                        Untagged::Esearch { all, .. } => Some(all),
                        _ => None,
                    }) {
                        return Ok(all);
                    }
                }
                Err(e) if e.is_negotiation_failure() => {}
                Err(e) => return Err(e),
            }
        }
        match client.run_collect(&Command::UidSearchAll) {
            Ok(resp) => {
                count.observe(&resp.untagged);
                Ok(resp
                    .untagged
                    .into_iter()
                    .find_map(|u| match u {
                        Untagged::Search(uids) => Some(uids),
                        _ => None,
                    })
                    .unwrap_or_default())
            }
            Err(e) if e.is_negotiation_failure() => UidSearch::via_fetch(client, count),
            Err(e) => Err(e),
        }
    }

    fn via_fetch(client: &mut ImapClient, count: &mut MessageCount) -> Result<Vec<u32>, ImapError> {
        let resp = client.run_collect(&Command::UidFetchAllUids)?;
        count.observe(&resp.untagged);
        let mut out = Vec::new();
        for u in resp.untagged {
            if let Untagged::Fetch { items, .. } = u {
                out.extend(items.into_iter().filter_map(|(n, v)| match v {
                    Value::Number(num) if n == "UID" => u32::try_from(num).ok(),
                    _ => None,
                }));
            }
        }
        Ok(out)
    }
}
