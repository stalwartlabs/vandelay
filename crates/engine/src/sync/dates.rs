/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use time::format_description::well_known::Rfc3339 as Rfc3339Format;
use time::{OffsetDateTime, UtcOffset};

pub struct Rfc3339;

impl Rfc3339 {
    pub const EPOCH: &str = "1970-01-01T00:00:00Z";

    pub fn now() -> String {
        Rfc3339::format(OffsetDateTime::now_utc())
    }

    pub fn from_unix(secs: u64) -> String {
        i64::try_from(secs)
            .ok()
            .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs).ok())
            .map_or_else(|| Rfc3339::EPOCH.to_owned(), Rfc3339::format)
    }

    pub fn normalise(text: &str) -> Option<String> {
        OffsetDateTime::parse(text.trim(), &Rfc3339Format)
            .ok()?
            .to_offset(UtcOffset::UTC)
            .replace_nanosecond(0)
            .ok()?
            .format(&Rfc3339Format)
            .ok()
    }

    fn format(when: OffsetDateTime) -> String {
        when.format(&Rfc3339Format)
            .unwrap_or_else(|_| Rfc3339::EPOCH.to_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingDate {
    Now,
    Epoch,
}

impl MissingDate {
    pub fn resolve(self) -> String {
        match self {
            MissingDate::Now => Rfc3339::now(),
            MissingDate::Epoch => Rfc3339::EPOCH.to_owned(),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/dates/tests.rs"]
mod tests;
