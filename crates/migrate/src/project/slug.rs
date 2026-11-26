/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};

const HASH_BYTES: usize = 4;
const READABLE_MAX: usize = 64;
const SEPARATOR: char = '-';
const REPLACEMENT: char = '_';

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Slug(Box<str>);

impl Slug {
    pub fn of(address: &str) -> Slug {
        let readable = address.len().min(READABLE_MAX);
        let mut slug = String::with_capacity(1 + readable + 1 + HASH_BYTES * 2);
        if address
            .split_once('.')
            .is_some_and(|(label, _)| is_reserved(label))
        {
            slug.push(REPLACEMENT);
        }
        slug.extend(address.bytes().take(READABLE_MAX).map(|byte| {
            let byte = byte.to_ascii_lowercase();
            if byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'.' | b'_' | b'-')
            {
                char::from(byte)
            } else {
                REPLACEMENT
            }
        }));
        slug.push(SEPARATOR);
        let hash = blake3::hash(address.as_bytes());
        let &[a, b, c, d, ..] = hash.as_bytes();
        let _ = write!(slug, "{a:02x}{b:02x}{c:02x}{d:02x}");
        Slug(slug.into_boxed_str())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_reserved(label: &str) -> bool {
    hashify::set_ignore_case!(
        label.as_bytes(),
        "con",
        "prn",
        "aux",
        "nul",
        "com0",
        "com1",
        "com2",
        "com3",
        "com4",
        "com5",
        "com6",
        "com7",
        "com8",
        "com9",
        "lpt0",
        "lpt1",
        "lpt2",
        "lpt3",
        "lpt4",
        "lpt5",
        "lpt6",
        "lpt7",
        "lpt8",
        "lpt9",
    )
}

impl fmt::Display for Slug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
