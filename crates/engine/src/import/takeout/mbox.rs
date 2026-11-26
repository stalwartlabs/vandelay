/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::mem;
use std::path::Path;
use std::str;

use time::{Date, Month, OffsetDateTime, Time, UtcOffset};

use crate::error::Error;
use crate::sync::dates::{MissingDate, Rfc3339};

pub struct MessageIterator<T> {
    reader: T,
    message: Option<Message>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Message {
    internal_date: u64,
    contents: Vec<u8>,
}

impl<T> MessageIterator<T>
where
    T: BufRead,
{
    pub fn new(reader: T) -> MessageIterator<T> {
        MessageIterator {
            reader,
            message: None,
        }
    }
}

impl MessageIterator<BufReader<File>> {
    pub fn open(path: &Path) -> Result<Self, Error> {
        File::open(path)
            .map(|file| MessageIterator::new(BufReader::new(file)))
            .map_err(|e| Error::Partial(format!("open {path:?}: {e}")))
    }
}

impl<T> Iterator for MessageIterator<T>
where
    T: BufRead,
{
    type Item = io::Result<Message>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut line = Vec::with_capacity(80);

        loop {
            match self.reader.read_until(b'\n', &mut line) {
                Ok(0) => return self.message.take().map(Ok),
                Ok(_) => {}
                Err(e) => return Some(Err(e)),
            }

            if let Some(envelope) = line.strip_prefix(b"From ") {
                let finished = self.message.take().map(Ok);
                self.message = Some(Message::from_envelope(envelope));
                if finished.is_some() {
                    return finished;
                }
                line.clear();
                continue;
            }

            if let Some(message) = &mut self.message {
                match line.split_first() {
                    Some((b'>', unquoted)) if Message::is_quoted_from(unquoted) => {
                        message.contents.extend_from_slice(unquoted);
                    }
                    _ => message.contents.extend_from_slice(&line),
                }
            }
            line.clear();
        }
    }
}

pub struct HeaderIterator<T> {
    reader: T,
    line: Vec<u8>,
    header: Vec<u8>,
    in_header: bool,
}

impl<T> HeaderIterator<T>
where
    T: BufRead,
{
    pub fn new(reader: T) -> HeaderIterator<T> {
        HeaderIterator {
            reader,
            line: Vec::with_capacity(80),
            header: Vec::with_capacity(1024),
            in_header: false,
        }
    }

    pub fn next_header(&mut self) -> io::Result<Option<&[u8]>> {
        self.header.clear();
        loop {
            self.line.clear();
            if self.reader.read_until(b'\n', &mut self.line)? == 0 {
                let pending = mem::replace(&mut self.in_header, false);
                return Ok(pending.then_some(self.header.as_slice()));
            }
            if self.line.starts_with(b"From ") {
                if self.in_header {
                    return Ok(Some(&self.header));
                }
                self.in_header = true;
                continue;
            }
            if !self.in_header {
                continue;
            }
            if matches!(self.line.as_slice(), b"\n" | b"\r\n") {
                self.in_header = false;
                return Ok(Some(&self.header));
            }
            self.header.extend_from_slice(&self.line);
        }
    }
}

impl HeaderIterator<BufReader<File>> {
    pub fn open(path: &Path) -> io::Result<Self> {
        File::open(path).map(|file| HeaderIterator::new(BufReader::new(file)))
    }
}

impl Message {
    fn from_envelope(envelope: &[u8]) -> Self {
        let envelope = str::from_utf8(envelope).unwrap_or("");
        let date = envelope.split_once(' ').map_or("", |(_, rest)| rest);
        Self {
            internal_date: EnvelopeDate::parse(date).unwrap_or(0),
            contents: Vec::with_capacity(1024),
        }
    }

    fn is_quoted_from(mut line: &[u8]) -> bool {
        while let [b'>', rest @ ..] = line {
            line = rest;
        }
        line.starts_with(b"From ")
    }

    pub fn received_at(&self, date_header: Option<String>) -> String {
        if self.internal_date > 0 {
            return Rfc3339::from_unix(self.internal_date);
        }
        date_header.unwrap_or_else(|| MissingDate::Now.resolve())
    }

    pub fn contents(&self) -> &[u8] {
        &self.contents
    }
}

struct EnvelopeDate;

impl EnvelopeDate {
    fn parse(s: &str) -> Option<u64> {
        let mut parts = s.split_whitespace();
        let (month, day, time, offset, year) = match (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) {
            (Some(_), Some(month), Some(day), Some(time), Some(year), None, None) => {
                (month, day, time, None, year)
            }
            (Some(_), Some(month), Some(day), Some(time), Some(offset), Some(year), None) => {
                (month, day, time, Some(offset), year)
            }
            _ => return None,
        };

        let month = EnvelopeDate::month(month)?;
        let day: u8 = day.parse().ok()?;
        let (hour, minute, second) = EnvelopeDate::hms(time)?;
        let year: i32 = year.parse().ok()?;
        let offset = match offset {
            Some(offset) => EnvelopeDate::offset(offset)?,
            None => UtcOffset::UTC,
        };

        let date = Date::from_calendar_date(year, month, day).ok()?;
        let time = Time::from_hms(hour, minute, second).ok()?;
        let ts = OffsetDateTime::new_in_offset(date, time, offset).unix_timestamp();
        u64::try_from(ts).ok()
    }

    fn month(s: &str) -> Option<Month> {
        hashify::map_ignore_case!(s.as_bytes(), Month,
            "jan" => Month::January,
            "feb" => Month::February,
            "mar" => Month::March,
            "apr" => Month::April,
            "may" => Month::May,
            "jun" => Month::June,
            "jul" => Month::July,
            "aug" => Month::August,
            "sep" => Month::September,
            "oct" => Month::October,
            "nov" => Month::November,
            "dec" => Month::December,
        )
        .copied()
    }

    fn hms(s: &str) -> Option<(u8, u8, u8)> {
        let mut it = s.split(':');
        let h: u8 = it.next()?.parse().ok()?;
        let m: u8 = it.next()?.parse().ok()?;
        let sec: u8 = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        Some((h, m, sec))
    }

    fn offset(s: &str) -> Option<UtcOffset> {
        let (sign, digits) = match s.as_bytes() {
            [b'+', digits @ ..] => (1i8, digits),
            [b'-', digits @ ..] => (-1i8, digits),
            _ => return None,
        };
        let [h1, h2, m1, m2] = digits else {
            return None;
        };
        let hh: i8 = str::from_utf8(&[*h1, *h2]).ok()?.parse().ok()?;
        let mm: i8 = str::from_utf8(&[*m1, *m2]).ok()?.parse().ok()?;
        UtcOffset::from_hms(sign * hh, sign * mm, 0).ok()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/takeout/mbox/tests.rs"]
mod tests;
