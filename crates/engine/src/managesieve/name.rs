/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

const MAX_QUOTED_LEN: usize = 1024;

#[derive(Debug, Clone, Copy)]
pub struct SieveString<'a>(pub &'a str);

impl SieveString<'_> {
    pub fn can_be_quoted(self) -> bool {
        let bytes = self.0.as_bytes();
        bytes.len() <= MAX_QUOTED_LEN
            && bytes
                .iter()
                .all(|&b| b == b'\t' || (0x20..=0x7e).contains(&b))
    }
}

impl fmt::Display for SieveString<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.can_be_quoted() {
            f.write_str("\"")?;
            for part in self.0.split_inclusive(['"', '\\']) {
                match part.strip_suffix(['"', '\\']) {
                    Some(head) => {
                        f.write_str(head)?;
                        f.write_str("\\")?;
                        f.write_str(part.get(head.len()..).unwrap_or_default())?;
                    }
                    None => f.write_str(part)?,
                }
            }
            f.write_str("\"")
        } else {
            write!(f, "{{{}+}}\r\n{}", self.0.len(), self.0)
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/managesieve/name/tests.rs"]
mod tests;
