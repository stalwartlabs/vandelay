/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use encodify::utf7::{self, Utf7};

use super::error::ImapError;

const RECEIVED_NAME: Utf7 = utf7::IMAP.lenient();
const INBOX: &str = "INBOX";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameEncoding {
    ModifiedUtf7,
    Utf8,
}

impl NameEncoding {
    pub fn mailbox(self, wire: &str) -> Result<String, ImapError> {
        let mut name = self.decode(wire)?;
        if name.eq_ignore_ascii_case(INBOX) {
            name.make_ascii_uppercase();
        }
        Ok(name)
    }

    pub fn decode(self, wire: &str) -> Result<String, ImapError> {
        if self == NameEncoding::Utf8 || NameEncoding::ends_in_open_shift(wire) {
            return Ok(wire.to_owned());
        }
        RECEIVED_NAME
            .decode(wire)
            .map_err(|e| ImapError::Parse(format!("modified UTF-7 mailbox name: {e}")))
    }

    fn ends_in_open_shift(name: &str) -> bool {
        name.rsplit_once('&')
            .is_some_and(|(_, tail)| !tail.is_empty() && !tail.contains('-'))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/imap/name/tests.rs"]
mod tests;
