/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone};
use chrono_tz::Tz;
use serde_json::{Map, Value};

pub const MIDNIGHT: &str = "T00:00:00";
const END_OF_DAY: &str = "23:59:59";
const MIDNIGHT_FIELD: &str = "00";
const HALF_DAY: TimeDelta = TimeDelta::hours(12);
const OUTLOOK_NO_DATE_YEAR: i32 = 4500;
const LOCAL_DATE_TIME: &str = "%Y-%m-%dT%H:%M:%S%.f";
const DATE_LEN: usize = 10;
const UTC_DATE_TIME: &str = "%Y-%m-%dT%H:%M:%SZ";

#[derive(Debug, Clone, Copy)]
pub struct WireDate<'a>(pub &'a str);

#[derive(Debug, Clone, Copy)]
pub struct AllDayKey(pub NaiveDate);

impl fmt::Display for AllDayKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{MIDNIGHT}", self.0)
    }
}

impl WireDate<'_> {
    pub fn nearest_midnight(self, iana: Option<&str>) -> Option<NaiveDate> {
        let trimmed = self.0.trim();
        let local = match DateTime::parse_from_rfc3339(trimmed) {
            Ok(instant) => match iana.and_then(|tz| tz.parse::<Tz>().ok()) {
                Some(tz) => instant.with_timezone(&tz).naive_local(),
                None => instant.naive_local(),
            },
            Err(_) => NaiveDateTime::parse_from_str(trimmed, LOCAL_DATE_TIME)
                .or_else(|_| {
                    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
                        .map(|d| d.and_time(NaiveTime::MIN))
                })
                .ok()?,
        };
        local.checked_add_signed(HALF_DAY).map(|dt| dt.date())
    }

    pub fn utc_in(self, iana: &str) -> Option<String> {
        let trimmed = self.0.trim();
        let instant = match DateTime::parse_from_rfc3339(trimmed) {
            Ok(instant) => instant.naive_utc(),
            Err(_) => {
                let local = NaiveDateTime::parse_from_str(trimmed, LOCAL_DATE_TIME).ok()?;
                let tz = iana.parse::<Tz>().ok()?;
                tz.from_local_datetime(&local).earliest()?.naive_utc()
            }
        };
        Some(instant.format(UTC_DATE_TIME).to_string())
    }

    pub fn all_day(self, iana: Option<&str>) -> Option<NaiveDate> {
        let trimmed = self.0.trim();
        let instant = DateTime::parse_from_rfc3339(trimmed)
            .map(|dt| dt.naive_utc())
            .or_else(|_| NaiveDateTime::parse_from_str(trimmed, LOCAL_DATE_TIME))
            .ok()?;
        if instant.time() == NaiveTime::MIN {
            return Some(instant.date());
        }
        let local = match iana.and_then(|tz| tz.parse::<Tz>().ok()) {
            Some(tz) => tz.from_utc_datetime(&instant).naive_local(),
            None => instant,
        };
        local.checked_add_signed(HALF_DAY).map(|dt| dt.date())
    }

    pub fn is_outlook_no_date(self) -> bool {
        self.0
            .trim()
            .split_once('-')
            .and_then(|(year, _)| year.parse::<i32>().ok())
            .is_some_and(|year| year >= OUTLOOK_NO_DATE_YEAR)
    }

    pub fn partial_date(self) -> Option<Value> {
        if self.is_outlook_no_date() {
            return None;
        }
        let date = self.nearest_midnight(None)?;
        let mut o = Map::new();
        o.insert("@type".to_owned(), Value::from("PartialDate"));
        if date.year() > 0 {
            o.insert("year".to_owned(), Value::from(date.year()));
        }
        o.insert("month".to_owned(), Value::from(date.month()));
        o.insert("day".to_owned(), Value::from(date.day()));
        Some(Value::Object(o))
    }

    pub fn without_fraction(self) -> String {
        let raw = self.0;
        let trimmed = raw.trim_end_matches('Z');
        let base = trimmed.split_once('.').map_or(trimmed, |(base, _)| base);
        let mut out = String::with_capacity(base.len() + 1);
        out.push_str(base);
        if raw.ends_with('Z') {
            out.push('Z');
        }
        out
    }

    pub fn recurrence_until(self) -> Option<String> {
        let trimmed = self.0.trim();
        let date = trimmed
            .get(..DATE_LEN)
            .filter(|d| WireDate::is_calendar_date(d))?;
        let mut out = String::with_capacity(DATE_LEN + 1 + END_OF_DAY.len());
        out.push_str(date);
        out.push('T');
        let clock = trimmed
            .get(DATE_LEN..)
            .and_then(|rest| rest.strip_prefix(['T', 't']))
            .and_then(WireDate::clock_time);
        match clock {
            Some((hour, minute, second)) => {
                let _ = write!(out, "{hour}:{minute}:{second}");
            }
            None => out.push_str(END_OF_DAY),
        }
        Some(out)
    }

    fn is_calendar_date(value: &str) -> bool {
        let [y0, y1, y2, y3, b'-', m0, m1, b'-', d0, d1] = value.as_bytes() else {
            return false;
        };
        [y0, y1, y2, y3, m0, m1, d0, d1]
            .into_iter()
            .all(u8::is_ascii_digit)
    }

    fn clock_time(rest: &str) -> Option<(&str, &str, &str)> {
        let raw = rest
            .split_once(['Z', 'z', '+'])
            .or_else(|| rest.split_once('-'))
            .map_or(rest, |(clock, _)| clock);
        let mut parts = raw.split(':');
        let hour = WireDate::two_digits(parts.next()?)?;
        let minute = WireDate::two_digits(parts.next().unwrap_or(MIDNIGHT_FIELD))?;
        let second = match parts.next() {
            Some(s) => WireDate::two_digits(s.split('.').next().unwrap_or(MIDNIGHT_FIELD))?,
            None => MIDNIGHT_FIELD,
        };
        Some((hour, minute, second))
    }

    fn two_digits(value: &str) -> Option<&str> {
        let v = value.trim();
        (v.len() == 2 && v.bytes().all(|b| b.is_ascii_digit())).then_some(v)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/exchange/date/tests.rs"]
mod tests;
