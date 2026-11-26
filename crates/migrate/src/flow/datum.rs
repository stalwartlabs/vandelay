/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};

use time::{OffsetDateTime, UtcOffset};

use super::msg::Locale;
use super::view::Datum;

pub const ABSENT: &str = "-";
const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
const KIB: u64 = 1024;
const SECS_PER_MINUTE: u64 = 60;
const SECS_PER_HOUR: u64 = 3600;
const SECS_PER_DAY: u64 = 86_400;

impl Datum {
    pub fn write(&self, locale: Locale, out: &mut String) -> fmt::Result {
        match self {
            Datum::Text(text) => out.write_str(text),
            Datum::Msg { msg, args } => msg.write(locale, args, out),
            Datum::Absent => out.write_str(ABSENT),
            Datum::Time(at) => write_time(at, out),
            Datum::Count(n) => write_count(*n, out),
            Datum::Bytes(n) => write_bytes(*n, out),
            Datum::Seconds(n) => write_seconds(*n, out),
        }
    }
}

pub fn write_count(n: u64, out: &mut String) -> fmt::Result {
    let start = out.len();
    write!(out, "{n}")?;
    let mut at = start + (out.len() - start) % 3;
    if at == start {
        at += 3;
    }
    while at < out.len() {
        out.insert(at, ',');
        at += 4;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rounding {
    Down,
    Up,
}

pub fn write_bytes(n: u64, out: &mut String) -> fmt::Result {
    Rounding::Down.write_bytes(n, out)
}

impl Rounding {
    pub fn write_bytes(self, n: u64, out: &mut String) -> fmt::Result {
        if n < KIB {
            return write!(out, "{n} B");
        }
        let [first, rest @ ..] = UNITS;
        let (mut size, mut unit) = (KIB, first);
        for next in rest {
            if n / size < KIB {
                break;
            }
            size *= KIB;
            unit = next;
        }
        let (scaled, size) = (u128::from(n) * 10, u128::from(size));
        let tenths = match self {
            Rounding::Down => scaled / size,
            Rounding::Up => scaled.div_ceil(size),
        };
        write!(out, "{}.{} {unit}", tenths / 10, tenths % 10)
    }
}

pub fn write_seconds(n: u64, out: &mut String) -> fmt::Result {
    let (days, rest) = (n / SECS_PER_DAY, n % SECS_PER_DAY);
    let (hours, rest) = (rest / SECS_PER_HOUR, rest % SECS_PER_HOUR);
    let (minutes, seconds) = (rest / SECS_PER_MINUTE, rest % SECS_PER_MINUTE);
    let parts = [(days, 'd'), (hours, 'h'), (minutes, 'm'), (seconds, 's')];
    let mut first = true;
    for (value, unit) in parts {
        if value == 0 && !(first && unit == 's') {
            continue;
        }
        if !first {
            out.push(' ');
        }
        write!(out, "{value}{unit}")?;
        first = false;
    }
    Ok(())
}

pub fn write_time(at: &OffsetDateTime, out: &mut String) -> fmt::Result {
    let at = at.to_offset(UtcOffset::UTC);
    write!(
        out,
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute()
    )
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/datum/tests.rs"]
mod tests;
