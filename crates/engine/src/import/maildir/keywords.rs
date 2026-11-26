/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use mail_parser::mailbox::maildir::Flag;
use time::OffsetDateTime;

use crate::import::imap::DeletedMessages;
use crate::sync::keywords::Keywords;

const MAX_DELIVERY_DIGITS: usize = 12;
const DELIVERY_CLOCK_SKEW_SECS: u64 = 86_400;

#[derive(Debug, Default)]
pub(super) struct Translation {
    pub keywords: Keywords,
    pub has_trashed_flag: bool,
}

impl Translation {
    pub fn from_flags(flags: &[Flag], deleted: DeletedMessages) -> Translation {
        let mut out = Translation {
            keywords: Keywords::with_capacity(flags.len()),
            has_trashed_flag: false,
        };
        for flag in flags {
            match flag {
                Flag::Passed => out.keywords.push("$forwarded"),
                Flag::Replied => out.keywords.push("$answered"),
                Flag::Seen => out.keywords.push("$seen"),
                Flag::Draft => out.keywords.push("$draft"),
                Flag::Flagged => out.keywords.push("$flagged"),
                Flag::Trashed => {
                    out.has_trashed_flag = true;
                    if deleted == DeletedMessages::Keep {
                        out.keywords.push("$deleted");
                    }
                }
            }
        }
        out.keywords.sort();
        out
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct MaildirFilename<'a>(pub &'a str);

impl<'a> MaildirFilename<'a> {
    pub fn flags(self) -> Vec<Flag> {
        let Some((_, info)) = self.0.rsplit_once("2,") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &ch in info.as_bytes() {
            match ch {
                b'P' => out.push(Flag::Passed),
                b'R' => out.push(Flag::Replied),
                b'S' => out.push(Flag::Seen),
                b'T' => out.push(Flag::Trashed),
                b'D' => out.push(Flag::Draft),
                b'F' => out.push(Flag::Flagged),
                other if !other.is_ascii_alphanumeric() => break,
                _ => {}
            }
        }
        out
    }

    pub fn unique_id(self) -> &'a str {
        self.0.split_once(':').map_or(self.0, |(unique, _)| unique)
    }

    pub fn delivery_time(self) -> Option<u64> {
        let digits = self
            .0
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or_default();
        if digits.is_empty() || digits.len() > MAX_DELIVERY_DIGITS {
            return None;
        }
        let secs: u64 = digits.parse().ok()?;
        if secs == 0 {
            return None;
        }
        let now = u64::try_from(OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0);
        if secs > now.saturating_add(DELIVERY_CLOCK_SKEW_SECS) {
            return None;
        }
        Some(secs)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/maildir/keywords/tests.rs"]
mod tests;
