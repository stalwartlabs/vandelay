/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use rusqlite::types::{ToSql, ToSqlOutput};
use rusqlite::{Connection, OptionalExtension, params};

use super::{SourceId, Store};

macro_rules! source_kinds {
    ($($variant:ident => $token:literal, $label:literal;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum SourceKind {
            $($variant,)+
        }

        impl SourceKind {
            pub const ALL: [SourceKind; [$(SourceKind::$variant),+].len()] =
                [$(SourceKind::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(SourceKind::$variant => $token,)+
                }
            }

            pub const fn label(self) -> &'static str {
                match self {
                    $(SourceKind::$variant => $label,)+
                }
            }

            pub fn parse(token: &str) -> Option<SourceKind> {
                hashify::map!(token.as_bytes(), SourceKind, $($token => SourceKind::$variant,)+)
                    .copied()
            }
        }
    };
}

source_kinds! {
    Jmap => "jmap", "JMAP";
    Imap => "imap", "IMAP";
    CalDav => "caldav", "CalDAV";
    CardDav => "carddav", "CardDAV";
    WebDav => "webdav", "WebDAV";
    LocalDav => "localdav", "Calendar and contact files";
    ManageSieve => "managesieve", "ManageSieve";
    Maildir => "maildir", "Maildir";
    Takeout => "takeout", "Google Takeout";
    ExchangeEws => "exchange_ews", "Exchange (EWS)";
    ExchangeGraph => "exchange_graph", "Exchange (Graph)";
    Gmail => "gmail", "Gmail";
    Google => "google", "Google Calendar and Contacts";
    Settings => "settings", "Settings";
    Zimbra => "zimbra", "Zimbra";
    ZimbraFiles => "zimbra_files", "Zimbra Briefcase";
}

impl SourceKind {
    pub const fn rivals(self) -> &'static [SourceKind] {
        match self {
            SourceKind::Gmail => &[SourceKind::Imap],
            SourceKind::Imap => &[SourceKind::Gmail, SourceKind::Zimbra],
            SourceKind::Zimbra => &[SourceKind::Imap],
            _ => &[],
        }
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ToSql for SourceKind {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.as_str()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceKey<'k> {
    pub kind: SourceKind,
    pub url: &'k str,
    pub account_id: &'k str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceChange {
    Reject,
    Allow,
    Replace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherSource {
    pub id: SourceId,
    pub url: String,
    pub account_id: String,
    pub username: String,
}

#[derive(Clone, Copy)]
pub struct Sources<'a> {
    conn: &'a Connection,
}

impl<'a> Store<'a> {
    pub fn sources(self) -> Sources<'a> {
        Sources { conn: self.conn }
    }
}

impl Sources<'_> {
    pub fn find(&self, key: &SourceKey<'_>) -> rusqlite::Result<Option<SourceId>> {
        self.conn
            .query_row(
                "SELECT id FROM sources WHERE kind = ?1 AND session_url = ?2 AND account_id = ?3",
                params![key.kind, key.url, key.account_id],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn of_kind(&self, kind: SourceKind) -> rusqlite::Result<Vec<SourceId>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id FROM sources WHERE kind = ?1 ORDER BY id")?;
        stmt.query_map([kind], |row| row.get(0))?.collect()
    }

    pub fn conflicting(&self, key: &SourceKey<'_>) -> rusqlite::Result<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT session_url, account_id FROM sources
                 WHERE kind = ?1 AND NOT (session_url = ?2 AND account_id = ?3) LIMIT 1",
                params![key.kind, key.url, key.account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
    }

    pub fn recorded(&self, kind: SourceKind) -> rusqlite::Result<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT session_url, account_id FROM sources WHERE kind = ?1 ORDER BY id LIMIT 1",
                [kind],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
    }

    pub fn others(&self, key: &SourceKey<'_>) -> rusqlite::Result<Vec<OtherSource>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_url, account_id, username FROM sources
             WHERE kind = ?1 AND NOT (session_url = ?2 AND account_id = ?3) ORDER BY id",
        )?;
        stmt.query_map(params![key.kind, key.url, key.account_id], |row| {
            Ok(OtherSource {
                id: row.get(0)?,
                url: row.get(1)?,
                account_id: row.get(2)?,
                username: row.get(3)?,
            })
        })?
        .collect()
    }

    pub fn upsert(
        &self,
        key: &SourceKey<'_>,
        account_name: Option<&str>,
        username: &str,
    ) -> rusqlite::Result<SourceId> {
        self.conn.execute(
            "INSERT INTO sources (kind, session_url, account_id, account_name, username)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (kind, session_url, account_id)
             DO UPDATE SET account_name = excluded.account_name, username = excluded.username",
            params![key.kind, key.url, key.account_id, account_name, username],
        )?;
        self.find(key)
            .map(|found| found.unwrap_or_else(|| SourceId(self.conn.last_insert_rowid())))
    }

    pub fn rekey(&self, id: SourceId, account_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE OR IGNORE sources SET account_id = ?2,
             account_name = CASE WHEN account_name = account_id THEN ?2 ELSE account_name END
             WHERE id = ?1",
            params![id, account_id],
        )?;
        Ok(())
    }

    pub fn rekey_url(&self, id: SourceId, session_url: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE OR IGNORE sources SET session_url = ?2 WHERE id = ?1",
            params![id, session_url],
        )?;
        Ok(())
    }

    pub fn delete(&self, id: SourceId) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM sources WHERE id = ?1", [id])?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/archive/sources/tests.rs"]
mod tests;
