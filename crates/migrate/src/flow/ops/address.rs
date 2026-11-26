/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Display};

use rusqlite::{Connection, OptionalExtension};
use vandelay_stalwart::provision::desired::EmailAddress;

use crate::flow::api::AccountRef;
use crate::jobs::AccountId;
use crate::project::ProjectError;
use crate::text::ExactText;

use super::OpsError;

const ACCOUNTS_BY_SOURCE: &str = "SELECT a.id, p.address, a.target_address FROM accounts a \
     JOIN principals p ON p.id = a.principal WHERE p.address = ?1 ORDER BY a.id";
const ACCOUNT_BY_TARGET: &str = "SELECT a.id, p.address, a.target_address FROM accounts a \
     JOIN principals p ON p.id = a.principal WHERE a.target_address = ?1";
const ACCOUNT_SOURCE: &str = "SELECT p.address FROM accounts a \
     JOIN principals p ON p.id = a.principal WHERE a.id = ?1";
const SOURCE_PREFIX: &str = "source:";
const TARGET_PREFIX: &str = "target:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Addressed {
    pub id: AccountId,
    pub source: Box<str>,
    pub target: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Invalid,
    Unknown,
    Found(Vec<Addressed>),
    Ambiguous(Ambiguity),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ambiguity {
    pub address: Box<str>,
    pub source: Addressed,
    pub target: Addressed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sides {
    Source,
    Target,
    Both,
}

impl Lookup {
    pub fn read(conn: &Connection, entry: &str) -> Result<Lookup, ProjectError> {
        let (sides, address) = match (
            entry.strip_prefix(SOURCE_PREFIX),
            entry.strip_prefix(TARGET_PREFIX),
        ) {
            (Some(address), _) => (Sides::Source, address),
            (_, Some(address)) => (Sides::Target, address),
            _ => (Sides::Both, entry),
        };
        let Ok(address) = EmailAddress::parse(address) else {
            return Ok(Lookup::Invalid);
        };
        let address = address.as_str();
        let sources = match sides {
            Sides::Target => Vec::new(),
            Sides::Source | Sides::Both => addressed(conn, ACCOUNTS_BY_SOURCE, address)?,
        };
        let target = match sides {
            Sides::Source => None,
            Sides::Target | Sides::Both => addressed(conn, ACCOUNT_BY_TARGET, address)?
                .into_iter()
                .next(),
        };
        Ok(match (sources.as_slice(), target) {
            ([], None) => Lookup::Unknown,
            (_, None) => Lookup::Found(sources),
            ([], Some(target)) => Lookup::Found(vec![target]),
            ([only], Some(target)) if only.id == target.id => Lookup::Found(vec![target]),
            ([first, ..], Some(target)) => Lookup::Ambiguous(Ambiguity {
                address: address.into(),
                source: first.clone(),
                target,
            }),
        })
    }
}

pub fn source_side(entry: &str) -> Option<&str> {
    match entry.strip_prefix(SOURCE_PREFIX) {
        Some(address) => Some(address),
        None => (!entry.starts_with(TARGET_PREFIX)).then_some(entry),
    }
}

pub fn source_address(conn: &Connection, id: AccountId) -> Result<Option<Box<str>>, ProjectError> {
    Ok(conn
        .prepare_cached(ACCOUNT_SOURCE)?
        .query_row([id.get()], |row| row.get(0))
        .optional()?)
}

pub fn override_source(conn: &Connection, account: &AccountRef) -> Result<EmailAddress, OpsError> {
    let source: Box<str> = match account {
        AccountRef::Id(id) => conn
            .prepare_cached(ACCOUNT_SOURCE)?
            .query_row([id.get()], |row| row.get(0))
            .optional()?
            .ok_or_else(|| OpsError::UnknownAccount(ExactText::boxed(id)))?,
        AccountRef::Address(entry) => match Lookup::read(conn, entry)? {
            Lookup::Invalid => return Err(OpsError::NotAnAddress(entry.clone())),
            Lookup::Unknown => {
                return source_side(entry)
                    .and_then(|source| EmailAddress::parse(source).ok())
                    .ok_or_else(|| OpsError::UnknownAccount(entry.clone()));
            }
            Lookup::Found(found) => found
                .into_iter()
                .next()
                .map(|found| found.source)
                .ok_or_else(|| OpsError::UnknownAccount(entry.clone()))?,
            Lookup::Ambiguous(ambiguity) => return Err(OpsError::Ambiguous(ambiguity)),
        },
    };
    EmailAddress::parse(&source).map_err(|_| {
        OpsError::State(ProjectError::StateMalformed {
            what: "principals.address",
        })
    })
}

impl Display for Addressed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} -> {}", self.source, self.target)
    }
}

impl Display for Ambiguity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Ambiguity {
            address,
            source,
            target,
        } = self;
        write!(
            f,
            "{address} is the source address of {source} and the target address of {target}; write {SOURCE_PREFIX}{address} or {TARGET_PREFIX}{address}"
        )
    }
}

fn addressed(
    conn: &Connection,
    query: &str,
    address: &str,
) -> Result<Vec<Addressed>, ProjectError> {
    let mut statement = conn.prepare_cached(query)?;
    let rows = statement.query_map([address], |row| {
        Ok(Addressed {
            id: AccountId::new(row.get(0)?),
            source: row.get(1)?,
            target: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
