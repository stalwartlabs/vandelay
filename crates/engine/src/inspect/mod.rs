/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod list;
mod tap;
mod tree;

use std::fmt::Display;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use crate::archive::sources::SourceKind;
use crate::archive::{Archive, BlobId};
use crate::error::Error;
use crate::logging::{ByteSize, Column, Grouped, Initial, Logger, Styled, Table, Tone};
use crate::net::http::LoggedUrl;
use crate::types::ObjectType;

pub use tap::{INSPECT_CAPACITY, InspectPage, InspectReply, InspectRequest, InspectTap};

const KEY_WIDTH: usize = 7;
const SUMMARY_COLUMNS: [Column; 2] = [Column::left("Type"), Column::right("Objects")];
const MAX_ROWS: usize = i64::MAX as usize;

pub struct Inspect {
    pub archive: PathBuf,
    pub request: InspectRequest,
    pub logger: Logger,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Page {
    pub limit: Option<usize>,
    pub offset: usize,
}

impl Inspect {
    pub fn run(&self, out: &mut impl Write) -> Result<(), Error> {
        let archive = Archive::open_read_only(&self.archive)?;
        self.request
            .page
            .note_ignored(&self.logger, self.request.target);
        self.request.write(archive.connection(), &self.archive, out)
    }
}

impl InspectRequest {
    pub fn render(&self, archive: &Path) -> InspectPage {
        let db = Archive::open_read_only(archive)?;
        let mut page = Vec::new();
        self.write(db.connection(), archive, &mut page)?;
        Ok(page)
    }

    fn write(&self, conn: &Connection, archive: &Path, out: &mut impl Write) -> Result<(), Error> {
        let view = View::new(conn, self.styled);
        match self.target {
            None => view.write_summary(archive, out),
            Some(ObjectType::Mailbox) => view.write_mailboxes(out),
            Some(ObjectType::FileNode) => view.write_file_nodes(out),
            Some(ty) => view.write_list(ty, self.page, out),
        }
    }
}

impl Page {
    fn bounded(self) -> Page {
        Page {
            limit: self.limit.map(|n| n.min(MAX_ROWS)),
            offset: self.offset.min(MAX_ROWS),
        }
    }

    fn note_ignored(self, logger: &Logger, target: Option<ObjectType>) {
        let Some(ty @ (ObjectType::Mailbox | ObjectType::FileNode)) = target else {
            return;
        };
        if self.limit.is_some() || self.offset > 0 {
            logger.note(format_args!(
                "--limit and --offset are ignored for {}; the tree always shows the full hierarchy",
                Initial::Lower(ty.label())
            ));
        }
    }
}

struct SourceRow {
    kind: String,
    session_url: String,
    account_id: String,
    account_name: Option<String>,
}

#[derive(Clone, Copy)]
struct View<'c> {
    conn: &'c Connection,
    styled: Styled,
}

impl<'c> View<'c> {
    fn new(conn: &'c Connection, styled: Styled) -> View<'c> {
        View { conn, styled }
    }

    fn key(self, out: &mut impl Write, key: &str, value: impl Display) -> io::Result<()> {
        writeln!(
            out,
            "{}  {value}",
            self.styled
                .paint(Tone::Heading, format_args!("{key:<KEY_WIDTH$}"))
        )
    }

    fn write_summary(self, archive: &Path, out: &mut impl Write) -> Result<(), Error> {
        let styled = self.styled;
        self.key(out, "Archive", archive.display())?;
        match self.source()? {
            Some(src) => {
                let kind = SourceKind::parse(&src.kind);
                let label = match kind {
                    Some(kind) => kind.label(),
                    None => src.kind.as_str(),
                };
                match kind {
                    Some(SourceKind::Jmap | SourceKind::Gmail | SourceKind::Settings) => self.key(
                        out,
                        "Source",
                        format_args!("{label}, {}", LoggedUrl(&src.session_url)),
                    )?,
                    _ => self.key(out, "Source", format_args!("{label}, {}", src.session_url))?,
                }
                match &src.account_name {
                    Some(name) if *name != src.account_id => {
                        self.key(out, "Account", format_args!("{name} ({})", src.account_id))?
                    }
                    _ => self.key(out, "Account", &src.account_id)?,
                }
            }
            None => self.key(out, "Source", styled.paint(Tone::Dim, "none recorded"))?,
        }
        let (blob_count, blob_bytes) = self.blob_totals()?;
        self.key(
            out,
            "Blobs",
            format_args!("{}, {}", Grouped(blob_count), ByteSize(blob_bytes)),
        )?;
        writeln!(out)?;
        let mut table = Table::new(&SUMMARY_COLUMNS);
        for ty in ObjectType::ALL {
            let n = self.count(ty)?;
            table
                .cell(ty.label(), (n == 0).then_some(Tone::Dim))
                .count(n, None);
        }
        table.write(styled, out)?;
        Ok(())
    }

    fn source(self) -> Result<Option<SourceRow>, Error> {
        Ok(self
            .conn
            .query_row(
                "SELECT kind, session_url, account_id, account_name FROM sources LIMIT 1",
                [],
                |r| {
                    Ok(SourceRow {
                        kind: r.get(0)?,
                        session_url: r.get(1)?,
                        account_id: r.get(2)?,
                        account_name: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    fn count(self, ty: ObjectType) -> Result<u64, Error> {
        let n: i64 =
            self.conn
                .query_row(&format!("SELECT COUNT(*) FROM {}", ty.table()), [], |r| {
                    r.get(0)
                })?;
        Ok(n as u64)
    }

    fn blob_totals(self) -> Result<(u64, u64), Error> {
        let (count, bytes): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(data)), 0) FROM blobs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((count as u64, bytes.max(0) as u64))
    }

    fn blob_summary(self, blob: BlobId) -> Result<String, Error> {
        let row = self
            .conn
            .query_row(
                "SELECT length(data), substr(lower(hex(hash)), 1, 12) FROM blobs WHERE id = ?1",
                params![blob],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(match row {
            Some((len, hex)) => format!("{} blake3={hex}", ByteSize(len.max(0) as u64)),
            None => format!("(missing blob #{blob})"),
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/inspect/tests.rs"]
mod tests;
