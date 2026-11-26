/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use quick_xml::events::BytesRef;

const SPECIAL: [char; 5] = ['&', '<', '>', '"', '\''];

#[derive(Debug, Clone, Copy)]
pub struct XmlEscape<'a>(pub &'a str);

impl XmlEscape<'_> {
    fn entity(special: u8) -> &'static str {
        match special {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => "&apos;",
        }
    }
}

impl fmt::Display for XmlEscape<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for piece in self.0.split_inclusive(SPECIAL) {
            match (piece.strip_suffix(SPECIAL), piece.as_bytes().last()) {
                (Some(text), Some(&special)) => {
                    f.write_str(text)?;
                    f.write_str(XmlEscape::entity(special))?;
                }
                _ => f.write_str(piece)?,
            }
        }
        Ok(())
    }
}

pub struct Entity;

impl Entity {
    pub fn resolve(name: &[u8]) -> Option<char> {
        hashify::map!(
            name,
            char,
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
        )
        .copied()
    }

    pub fn from_ref(reference: &BytesRef<'_>) -> Option<char> {
        match reference.resolve_char_ref() {
            Ok(Some(c)) => Some(c),
            _ => Entity::resolve(reference.as_bytes()),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/xml/tests.rs"]
mod tests;
