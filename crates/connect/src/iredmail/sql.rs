/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::str::FromStr;

use encodify::hex::decode_pair;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

use crate::dovecot::inventory::UsedSizes;
use crate::host::SqlEngine;

pub const MAX_ROWS: usize = 500_000;
pub const MAX_DATABASE: u16 = 1024;
const MAX_NAME: usize = 64;
pub const DEFAULT_DATABASE: &str = "vmail";
const MYSQL: &str = "mysql";
const POSTGRES: &str = "postgres";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SqlError {
    #[error("expected mysql or postgres, got {0:?}")]
    Engine(Box<str>),
    #[error(
        "the database must be a name or a PostgreSQL conninfo of 1 to {MAX_DATABASE} bytes, without control characters and not starting with '-'"
    )]
    Database,
    #[error(
        "the MariaDB database must be a plain name of 1 to {MAX_NAME} letters, digits, '_' or '$'"
    )]
    MysqlDatabase,
    #[error(
        "the PostgreSQL database must be a plain name or key=value pairs of dbname, user, host, port, sslmode and connect_timeout, without quotes or backslashes; put the password in ~/.pgpass"
    )]
    Conninfo,
    #[error("{table}: row {row} has {found} columns, expected {expected}")]
    Columns {
        table: &'static str,
        row: usize,
        found: usize,
        expected: usize,
    },
    #[error("{table}: row {row}, column {column} is not hex-encoded text")]
    Text {
        table: &'static str,
        row: usize,
        column: usize,
    },
    #[error("{table}: row {row}, column {column} is not UTF-8 text")]
    Utf8 {
        table: &'static str,
        row: usize,
        column: usize,
    },
    #[error("{table}: row {row}, column {column} is not an integer")]
    Integer {
        table: &'static str,
        row: usize,
        column: usize,
    },
    #[error("{table}: more than {MAX_ROWS} rows")]
    TooManyRows { table: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "&'static str")]
pub enum Engine {
    #[default]
    Mysql,
    Postgres,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Database(Box<str>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Location<'a> {
    pub dbname: Option<&'a str>,
    pub host: Option<&'a str>,
    pub port: Option<&'a str>,
}

pub struct Query {
    pub table: &'static str,
    pub(crate) mysql: &'static str,
    pub(crate) postgres: &'static str,
}

pub struct Row<'a, const N: usize> {
    table: &'static str,
    row: usize,
    columns: [&'a [u8]; N],
}

impl Engine {
    pub const fn name(self) -> &'static str {
        match self {
            Engine::Mysql => MYSQL,
            Engine::Postgres => POSTGRES,
        }
    }

    pub const fn host(self) -> SqlEngine {
        match self {
            Engine::Mysql => SqlEngine::Mysql,
            Engine::Postgres => SqlEngine::Postgres,
        }
    }

    const fn separator(self) -> u8 {
        match self {
            Engine::Mysql => b'\t',
            Engine::Postgres => b'|',
        }
    }

    pub fn check(self, database: &Database) -> Result<(), SqlError> {
        let text = database.as_str();
        let plain = text.len() <= MAX_NAME
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'));
        match self {
            Engine::Mysql if plain => Ok(()),
            Engine::Mysql => Err(SqlError::MysqlDatabase),
            Engine::Postgres if plain => Ok(()),
            Engine::Postgres => (!text.trim_ascii().is_empty()
                && text.split_ascii_whitespace().all(|pair| {
                    pair.split_once('=').is_some_and(|(key, value)| {
                        hashify::set!(
                            key.as_bytes(),
                            "dbname",
                            "user",
                            "host",
                            "port",
                            "sslmode",
                            "connect_timeout"
                        ) && !value.is_empty()
                            && !value
                                .bytes()
                                .any(|byte| matches!(byte, b'\'' | b'\\' | b'='))
                    })
                }))
            .then_some(())
            .ok_or(SqlError::Conninfo),
        }
    }

    pub(crate) fn finds(self, stored: &str, lookup: &str) -> bool {
        match self {
            Engine::Mysql => stored.eq_ignore_ascii_case(lookup),
            Engine::Postgres => stored == lookup,
        }
    }

    pub(crate) fn domain_key(self, stored: &str) -> Option<DomainName> {
        DomainName::parse_exact(stored)
            .ok()
            .filter(|key| self.finds(stored, key.as_str()))
    }

    pub(crate) fn address_key(self, stored: &str) -> Option<EmailAddress> {
        EmailAddress::parse_exact(stored)
            .ok()
            .filter(|key| self.finds(stored, key.as_str()))
    }

    pub(crate) fn used_sizes(self, query: &Query, output: &[u8]) -> Result<UsedSizes, SqlError> {
        let mut sizes = Vec::new();
        for row in self.rows::<2>(query, output) {
            let row = row?;
            if let (Some(address), Ok(bytes)) = (
                self.address_key(&row.text(0)?),
                u64::try_from(row.integer(1)?),
            ) {
                sizes.push((address, bytes));
            }
        }
        Ok(UsedSizes::new(sizes))
    }

    pub const fn query(self, query: &Query) -> &'static str {
        match self {
            Engine::Mysql => query.mysql,
            Engine::Postgres => query.postgres,
        }
    }

    pub fn rows<'a, const N: usize>(
        self,
        query: &Query,
        output: &'a [u8],
    ) -> impl Iterator<Item = Result<Row<'a, N>, SqlError>> {
        let table = query.table;
        let separator = self.separator();
        let output = output.strip_suffix(b"\n").unwrap_or(output);
        output
            .split(|byte| *byte == b'\n')
            .filter(move |_| !output.is_empty())
            .enumerate()
            .map(move |(index, line)| {
                let row = index + 1;
                if index == MAX_ROWS {
                    return Err(SqlError::TooManyRows { table });
                }
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                let mut columns = [&[][..]; N];
                let mut found = 0;
                for field in line.split(|byte| *byte == separator) {
                    if let Some(slot) = columns.get_mut(found) {
                        *slot = field;
                    }
                    found += 1;
                }
                if found != N {
                    return Err(SqlError::Columns {
                        table,
                        row,
                        found,
                        expected: N,
                    });
                }
                Ok(Row {
                    table,
                    row,
                    columns,
                })
            })
            .take(MAX_ROWS + 1)
    }
}

impl From<Engine> for &'static str {
    fn from(engine: Engine) -> &'static str {
        engine.name()
    }
}

impl TryFrom<String> for Engine {
    type Error = SqlError;

    fn try_from(name: String) -> Result<Engine, SqlError> {
        name.parse()
    }
}

impl FromStr for Engine {
    type Err = SqlError;

    fn from_str(name: &str) -> Result<Engine, SqlError> {
        hashify::fnc_map!(name.as_bytes(),
            "mysql" => Ok(Engine::Mysql),
            "postgres" => Ok(Engine::Postgres),
            _ => Err(SqlError::Engine(name.into()))
        )
    }
}

impl fmt::Display for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Database {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn plain(name: &'static str) -> Database {
        Database(name.into())
    }

    pub(crate) fn location(&self) -> Location<'_> {
        let mut location = Location::default();
        for pair in self.0.split_ascii_whitespace() {
            match pair.split_once('=') {
                None => location.dbname = Some(pair),
                Some((key, value)) => hashify::fnc_map!(key.as_bytes(),
                    "dbname" => location.dbname = Some(value),
                    "host" => location.host = Some(value),
                    "port" => location.port = Some(value),
                    _ => ()
                ),
            }
        }
        location
    }
}

impl Default for Database {
    fn default() -> Database {
        Database(DEFAULT_DATABASE.into())
    }
}

impl FromStr for Database {
    type Err = SqlError;

    fn from_str(name: &str) -> Result<Database, SqlError> {
        if name.is_empty()
            || name.len() > usize::from(MAX_DATABASE)
            || name.starts_with('-')
            || name.chars().any(char::is_control)
        {
            return Err(SqlError::Database);
        }
        Ok(Database(name.into()))
    }
}

impl fmt::Display for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for Database {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Database {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Database, D::Error> {
        let name = String::deserialize(deserializer)?;
        name.parse().map_err(serde::de::Error::custom)
    }
}

impl<const N: usize> Row<'_, N> {
    fn column(&self, column: usize) -> &[u8] {
        self.columns.get(column).copied().unwrap_or_default()
    }

    fn decode(&self, column: usize) -> Result<Vec<u8>, SqlError> {
        let invalid = || SqlError::Text {
            table: self.table,
            row: self.row,
            column: column + 1,
        };
        let (pairs, []) = self.column(column).as_chunks::<2>() else {
            return Err(invalid());
        };
        let mut out = Vec::with_capacity(pairs.len());
        for [high, low] in pairs {
            out.push(decode_pair(*high, *low).ok_or_else(invalid)?);
        }
        Ok(out)
    }

    pub fn secret(&self, column: usize) -> Result<Zeroizing<Vec<u8>>, SqlError> {
        self.decode(column).map(Zeroizing::new)
    }

    pub fn text(&self, column: usize) -> Result<String, SqlError> {
        String::from_utf8(self.decode(column)?).map_err(|_| SqlError::Utf8 {
            table: self.table,
            row: self.row,
            column: column + 1,
        })
    }

    pub fn integer(&self, column: usize) -> Result<i64, SqlError> {
        str::from_utf8(self.column(column))
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or(SqlError::Integer {
                table: self.table,
                row: self.row,
                column: column + 1,
            })
    }

    pub const fn number(&self) -> u64 {
        self.row as u64
    }

    pub fn flag(&self, column: usize) -> Result<bool, SqlError> {
        self.integer(column).map(|value| value == 1)
    }
}

macro_rules! column {
    (mysql text $name:literal) => {
        concat!("HEX(CONVERT(COALESCE(", $name, ",'') USING utf8mb4))")
    };
    (postgres text $name:literal) => {
        concat!("encode(convert_to(COALESCE(", $name, ",''),'UTF8'),'hex')")
    };
    ($engine:ident int $name:literal) => {
        $name
    };
}

pub(crate) use column;

macro_rules! queries {
    ($(
        $query:ident = $table:literal order $order:literal {
            $first_kind:ident $first:literal $(, $kind:ident $column:literal)* $(,)?
        }
    )+) => {
        $(
            pub const $query: $crate::iredmail::sql::Query = $crate::iredmail::sql::Query {
                table: $table,
                mysql: concat!(
                    "SELECT ", $crate::iredmail::sql::column!(mysql $first_kind $first),
                    $(", ", $crate::iredmail::sql::column!(mysql $kind $column),)*
                    " FROM ", $table, " ORDER BY ", $order
                ),
                postgres: concat!(
                    "SELECT ", $crate::iredmail::sql::column!(postgres $first_kind $first),
                    $(", ", $crate::iredmail::sql::column!(postgres $kind $column),)*
                    " FROM ", $table, " ORDER BY ", $order
                ),
            };
        )+
    };
}

pub(crate) use queries;

queries! {
    DOMAINS = "domain" order "domain" {
        text "domain", int "active", int "backupmx", text "transport",
    }
    ALIAS_DOMAINS = "alias_domain" order "alias_domain" {
        text "alias_domain", text "target_domain", int "active",
    }
    MAILBOXES = "mailbox" order "username" {
        text "username", text "password", text "name", text "domain", int "quota", int "active",
        int "enableimap", int "enableimapsecured", int "enablesieve", int "enablesievesecured",
        text "transport", text "allow_nets", int "enablesmtpsecured", int "enabledeliver",
    }
    FORWARDINGS = "forwardings" order "id" {
        int "id", text "address", text "forwarding", text "domain", int "active", int "is_maillist",
    }
    MAILLISTS = "maillists" order "id" {
        int "id", text "address", int "active",
    }
    ALIASES = "alias" order "address" {
        text "address", text "accesspolicy", int "active",
    }
    MODERATORS = "moderators" order "id" {
        int "id", text "address", text "moderator",
    }
    SHARES = "share_folder" order "from_user, to_user" {
        text "from_user", text "to_user",
    }
    ANYONE_SHARES = "anyone_shares" order "from_user" {
        text "from_user",
    }
    SENDER_BCC_USERS = "sender_bcc_user" order "username" {
        text "username", text "bcc_address", int "active",
    }
    SENDER_BCC_DOMAINS = "sender_bcc_domain" order "domain" {
        text "domain", text "bcc_address", int "active",
    }
    RECIPIENT_BCC_USERS = "recipient_bcc_user" order "username" {
        text "username", text "bcc_address", int "active",
    }
    RECIPIENT_BCC_DOMAINS = "recipient_bcc_domain" order "domain" {
        text "domain", text "bcc_address", int "active",
    }
    SENDER_RELAYHOSTS = "sender_relayhost" order "id" {
        int "id", text "account", text "relayhost",
    }
    USED_QUOTA = "used_quota" order "username" {
        text "username", int "bytes",
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/iredmail/sql/tests.rs"]
mod tests;
