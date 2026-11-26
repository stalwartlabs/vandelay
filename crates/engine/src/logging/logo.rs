/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::Styled;

const LARGE_LOGO_COLUMNS: u16 = 91;
const COMPACT_LOGO_COLUMNS: u16 = 79;
const LARGE_MARK_COLUMNS: u16 = 18;
const COMPACT_MARK_COLUMNS: u16 = 16;
const LARGE_ROWS: u16 = 8;
const COMPACT_ROWS: u16 = 7;
const LARGE_ANS: &str = include_str!("logo/large.ans").trim_ascii_end();
const LARGE_TXT: &str = include_str!("logo/large.txt").trim_ascii_end();
const COMPACT_ANS: &str = include_str!("logo/compact.ans").trim_ascii_end();
const COMPACT_TXT: &str = include_str!("logo/compact.txt").trim_ascii_end();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Logo {
    Large,
    Compact,
}

impl Logo {
    pub fn fitting(columns: Option<u16>) -> Logo {
        match columns {
            Some(columns) if columns >= LARGE_LOGO_COLUMNS => Logo::Large,
            _ => Logo::Compact,
        }
    }

    pub const fn text(self, styled: Styled) -> &'static str {
        match (self, styled) {
            (Logo::Large, Styled::Ansi) => LARGE_ANS,
            (Logo::Large, Styled::Plain) => LARGE_TXT,
            (Logo::Compact, Styled::Ansi) => COMPACT_ANS,
            (Logo::Compact, Styled::Plain) => COMPACT_TXT,
        }
    }

    pub const fn columns(self) -> u16 {
        match self {
            Logo::Large => LARGE_LOGO_COLUMNS,
            Logo::Compact => COMPACT_LOGO_COLUMNS,
        }
    }

    pub const fn mark_columns(self) -> u16 {
        match self {
            Logo::Large => LARGE_MARK_COLUMNS,
            Logo::Compact => COMPACT_MARK_COLUMNS,
        }
    }

    pub const fn rows(self) -> u16 {
        match self {
            Logo::Large => LARGE_ROWS,
            Logo::Compact => COMPACT_ROWS,
        }
    }

    pub fn parts(self) -> impl Iterator<Item = (&'static str, &'static str)> {
        let mark = usize::from(self.mark_columns());
        self.text(Styled::Plain).lines().map(move |line| {
            line.char_indices()
                .nth(mark)
                .and_then(|(at, _)| line.split_at_checked(at))
                .unwrap_or((line, ""))
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/logging/logo/tests.rs"]
mod tests;
