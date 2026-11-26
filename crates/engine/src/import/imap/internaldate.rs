/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use crate::error::Error;

#[derive(Debug, Clone, Copy)]
pub struct InternalDate<'a>(pub &'a str);

impl InternalDate<'_> {
    pub fn to_rfc3339(self) -> Result<String, Error> {
        let s = self.0.trim_start_matches(' ').trim_end();
        let (day, rest) = s
            .split_once('-')
            .ok_or_else(|| Error::Partial(format!("INTERNALDATE: missing day in {s:?}")))?;
        let (mon, rest) = rest
            .split_once('-')
            .ok_or_else(|| Error::Partial(format!("INTERNALDATE: missing month in {s:?}")))?;
        let (year, rest) = rest
            .split_once(' ')
            .ok_or_else(|| Error::Partial(format!("INTERNALDATE: missing year in {s:?}")))?;
        let (time, zone) = rest
            .split_once(' ')
            .ok_or_else(|| Error::Partial(format!("INTERNALDATE: missing zone in {s:?}")))?;
        let (h, ms) = time
            .split_once(':')
            .ok_or_else(|| Error::Partial(format!("INTERNALDATE: bad time {time:?}")))?;
        let (m, sec) = ms
            .split_once(':')
            .ok_or_else(|| Error::Partial(format!("INTERNALDATE: bad time {time:?}")))?;
        let day: u32 = day
            .trim()
            .parse()
            .map_err(|e| Error::Partial(format!("INTERNALDATE day {day:?}: {e}")))?;
        let mon_idx = InternalDate::month(mon)?;
        let year: i32 = year
            .parse()
            .map_err(|e| Error::Partial(format!("INTERNALDATE year {year:?}: {e}")))?;
        let h: u32 = h
            .parse()
            .map_err(|e| Error::Partial(format!("INTERNALDATE hour {h:?}: {e}")))?;
        let m: u32 = m
            .parse()
            .map_err(|e| Error::Partial(format!("INTERNALDATE minute {m:?}: {e}")))?;
        let sec: u32 = sec
            .parse()
            .map_err(|e| Error::Partial(format!("INTERNALDATE second {sec:?}: {e}")))?;
        let (sign, hh, mm) = InternalDate::zone(zone)?;
        let mut out = String::with_capacity(32);
        let _ = write!(
            out,
            "{year:04}-{mon_idx:02}-{day:02}T{h:02}:{m:02}:{sec:02}"
        );
        if hh == 0 && mm == 0 {
            out.push('Z');
        } else {
            let _ = write!(out, "{sign}{hh:02}:{mm:02}");
        }
        Ok(out)
    }

    fn month(s: &str) -> Result<u32, Error> {
        hashify::map!(s.as_bytes(), u32,
            "Jan" => 1,
            "Feb" => 2,
            "Mar" => 3,
            "Apr" => 4,
            "May" => 5,
            "Jun" => 6,
            "Jul" => 7,
            "Aug" => 8,
            "Sep" => 9,
            "Oct" => 10,
            "Nov" => 11,
            "Dec" => 12,
        )
        .copied()
        .ok_or_else(|| Error::Partial(format!("INTERNALDATE month {s:?}")))
    }

    fn zone(s: &str) -> Result<(char, u32, u32), Error> {
        let s = s.trim();
        let mut chars = s.chars();
        let (Some(sign), Some(hh), Some(mm), 5) = (chars.next(), s.get(1..3), s.get(3..5), s.len())
        else {
            return Err(Error::Partial(format!("INTERNALDATE zone {s:?}")));
        };
        if sign != '+' && sign != '-' {
            return Err(Error::Partial(format!("INTERNALDATE zone sign {sign}")));
        }
        let hh: u32 = hh
            .parse()
            .map_err(|e| Error::Partial(format!("INTERNALDATE zone hour: {e}")))?;
        let mm: u32 = mm
            .parse()
            .map_err(|e| Error::Partial(format!("INTERNALDATE zone min: {e}")))?;
        Ok((sign, hh, mm))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/imap/internaldate/tests.rs"]
mod tests;
