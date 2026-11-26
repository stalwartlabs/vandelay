/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs::File;
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::path::Path;

use memchr::memchr;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use vandelay_engine::logging::LogLevel;

use crate::control::frame::FRAME_MAX;
use crate::flow::api::LogLine;
use crate::flow::table::MAX_PAGE_SIZE;
use crate::flow::wire::LogLevelDef;
use crate::project::ProjectError;

const TEXT_MAX: usize = 16 * 1024;
const PAGE_MAX: usize = 512 * 1024;
const FIELDS_MAX: usize = 256;
const ESCAPED_MAX: usize = 6;
const LINE_MAX: usize = FIELDS_MAX + ESCAPED_MAX * (TEXT_MAX + ESCAPED_MAX);
const TEXT_END: &[u8] = b"\"}";
const TRUNCATED: &str = " ... <truncated>";

const _: () = assert!(
    ESCAPED_MAX * (PAGE_MAX + TEXT_MAX) + (MAX_PAGE_SIZE as usize + 1) * FIELDS_MAX < FRAME_MAX
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    #[serde(with = "LogLevelDef")]
    pub level: LogLevel,
    pub text: Box<str>,
}

pub(super) fn read(path: &Path, after: u64) -> Result<(Vec<LogLine>, u64), ProjectError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => return Err(ProjectError::io(path)(error)),
    };
    let mut reader = BufReader::new(file);
    let mut seq = 0_u64;
    while seq < after {
        if !skip_line(&mut reader).map_err(ProjectError::io(path))? {
            return read(path, 0);
        }
        seq += 1;
    }
    let last = after.saturating_add(u64::from(MAX_PAGE_SIZE));
    let mut buf = Vec::new();
    let mut lines = Vec::new();
    let mut size = 0;
    while seq < last && size < PAGE_MAX {
        let Some(stored) = Stored::next(&mut reader, &mut buf).map_err(ProjectError::io(path))?
        else {
            break;
        };
        seq += 1;
        if let Some(record) = stored.record(&mut buf) {
            size += record.text.len();
            lines.push(LogLine {
                seq,
                at: record.at,
                level: record.level,
                text: record.text,
            });
        }
    }
    Ok((lines, seq))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stored {
    Whole,
    Cut,
}

impl Stored {
    fn next(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<Option<Stored>> {
        buf.clear();
        let read = (&mut *reader)
            .take(LINE_MAX as u64)
            .read_until(b'\n', buf)?;
        if buf.last() == Some(&b'\n') {
            return Ok(Some(Stored::Whole));
        }
        if read < LINE_MAX {
            return Ok(None);
        }
        Ok(skip_line(reader)?.then_some(Stored::Cut))
    }

    fn record(self, buf: &mut Vec<u8>) -> Option<LogRecord> {
        let mut record: LogRecord = match self {
            Stored::Whole => serde_json::from_slice(buf).ok(),
            Stored::Cut => closed(buf),
        }?;
        if self == Stored::Cut || record.text.len() > TEXT_MAX {
            let mut text = record.text.into_string();
            text.truncate(text.floor_char_boundary(TEXT_MAX));
            text.push_str(TRUNCATED);
            record.text = text.into_boxed_str();
        }
        Some(record)
    }
}

fn closed(buf: &mut Vec<u8>) -> Option<LogRecord> {
    (0..ESCAPED_MAX).find_map(|_| {
        let len = buf.len();
        buf.extend_from_slice(TEXT_END);
        let record = serde_json::from_slice(buf).ok();
        buf.truncate(len.saturating_sub(1));
        record
    })
}

fn skip_line(reader: &mut impl BufRead) -> io::Result<bool> {
    loop {
        let available = match reader.fill_buf() {
            Ok([]) => return Ok(false),
            Ok(available) => available,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let len = available.len();
        match memchr(b'\n', available) {
            Some(end) => {
                reader.consume(end + 1);
                return Ok(true);
            }
            None => reader.consume(len),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/log/tests.rs"]
mod tests;
