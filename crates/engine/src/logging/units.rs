/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::{fmt, str};

const MAX_GROUPED_LEN: usize = 26;
const BYTE_UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
const KIB: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grouped(pub u64);

impl Grouped {
    pub fn width(self) -> usize {
        let digits = self.0.checked_ilog10().map_or(1, |l| l as usize + 1);
        digits + (digits - 1) / 3
    }

    fn render(self, buf: &mut [u8; MAX_GROUPED_LEN]) -> &str {
        let mut n = self.0;
        let mut start = MAX_GROUPED_LEN;
        let mut digits = 0;
        for slot in buf.iter_mut().rev() {
            start -= 1;
            if digits == 3 {
                *slot = b',';
                digits = 0;
                continue;
            }
            *slot = b'0' + (n % 10) as u8;
            digits += 1;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        buf.get(start..)
            .and_then(|s| str::from_utf8(s).ok())
            .unwrap_or_default()
    }
}

impl fmt::Display for Grouped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0u8; MAX_GROUPED_LEN];
        f.pad(self.render(&mut buf))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < KIB {
            return write!(f, "{} B", self.0);
        }
        let [mut unit, larger @ ..] = BYTE_UNITS;
        let mut value = self.0 as f64;
        for next in larger {
            if value < KIB as f64 {
                break;
            }
            value /= KIB as f64;
            unit = next;
        }
        write!(f, "{value:.1} {unit}")
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/logging/units/tests.rs"]
mod tests;
