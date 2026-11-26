/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ffi::OsString;
use std::fmt::Write;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction};

use crate::jobs::{AccountId, JobState};
use crate::project::slug::Slug;
use crate::project::{ACCOUNTS, ProjectDir, ProjectError, create_private_dir};

use super::StateHandle;
use super::audit::AuditAction;
use super::trash::SIDECARS;

const FIRST: &str = "SELECT path FROM archives WHERE account = ?1 ORDER BY n LIMIT 1";
const TARGET_ADDRESS: &str = "SELECT target_address FROM accounts WHERE id = ?1";
const TAKEN: &str = "SELECT EXISTS (SELECT 1 FROM archives WHERE path = ?1) \
     OR EXISTS (SELECT 1 FROM archive_trash WHERE path = ?1)";
const INSERT: &str = "INSERT INTO archives (account, n, path) VALUES (?1, ?2, ?3)";
const RETIRED: &str = "SELECT EXISTS (SELECT 1 FROM accounts WHERE id = ?1 AND state = ?2) \
     AND EXISTS (SELECT 1 FROM audit WHERE action = ?3 \
     AND json_extract(detail, '$.count') > 0)";
const EXTENSION: &str = "sqlite";
const FIRST_ARCHIVE: i64 = 1;
const MAX_ATTEMPT: u32 = 10_000;

pub fn archive(
    state: &StateHandle,
    project: &ProjectDir,
    account: AccountId,
) -> Result<PathBuf, ProjectError> {
    let root = project.root().to_path_buf();
    let relative = state.write(move |tx| allocate(tx, &root, account))?;
    let path = project.root().join(&*relative);
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    Ok(path)
}

pub fn existing(
    conn: &Connection,
    project: &ProjectDir,
    account: AccountId,
) -> Result<Option<PathBuf>, ProjectError> {
    Ok(conn
        .prepare_cached(FIRST)?
        .query_row([account.get()], |row| row.get::<_, Box<str>>(0))
        .optional()?
        .map(|relative| project.root().join(&*relative)))
}

pub fn retired(conn: &Connection, account: AccountId) -> Result<bool, ProjectError> {
    Ok(conn.prepare_cached(RETIRED)?.query_row(
        (
            account.get(),
            JobState::Completed.name(),
            AuditAction::ArchiveDelete.as_str(),
        ),
        |row| row.get(0),
    )?)
}

fn allocate(
    tx: &Transaction<'_>,
    root: &Path,
    account: AccountId,
) -> Result<Box<str>, ProjectError> {
    if let Some(path) = tx
        .prepare_cached(FIRST)?
        .query_row([account.get()], |row| row.get::<_, Box<str>>(0))
        .optional()?
    {
        return Ok(path);
    }
    let address: Box<str> = tx
        .prepare_cached(TARGET_ADDRESS)?
        .query_row([account.get()], |row| row.get(0))
        .optional()?
        .ok_or(ProjectError::UnknownAccount { id: account.get() })?;
    let mut dir = String::new();
    let _ = write!(dir, "{ACCOUNTS}/{}", Slug::of(&address));
    let path = fresh_path(tx, root, &dir, FIRST_ARCHIVE)?;
    tx.prepare_cached(INSERT)?
        .execute((account.get(), FIRST_ARCHIVE, &*path))?;
    Ok(path)
}

pub(crate) fn fresh_path(
    tx: &Transaction<'_>,
    root: &Path,
    dir: &str,
    n: i64,
) -> Result<Box<str>, ProjectError> {
    let mut taken = tx.prepare_cached(TAKEN)?;
    let mut path = String::new();
    for attempt in 0..MAX_ATTEMPT {
        path.clear();
        let _ = match attempt {
            0 => write!(path, "{dir}/{n}.{EXTENSION}"),
            k => write!(path, "{dir}/{n}-{k}.{EXTENSION}"),
        };
        if !taken.query_row([&path], |row| row.get::<_, bool>(0))? && !on_disk(&root.join(&path))? {
            return Ok(path.into_boxed_str());
        }
    }
    let dir = root.join(dir);
    Err(ProjectError::Io {
        source: io::Error::new(io::ErrorKind::AlreadyExists, "no unused archive file name"),
        path: dir,
    })
}

pub(crate) fn on_disk(file: &Path) -> Result<bool, ProjectError> {
    if file.try_exists().map_err(ProjectError::io(file))? {
        return Ok(true);
    }
    let mut name = OsString::with_capacity(file.as_os_str().len() + SIDECARS[0].len());
    for suffix in SIDECARS {
        name.clear();
        name.push(file.as_os_str());
        name.push(suffix);
        let sidecar = Path::new(&name);
        if sidecar.try_exists().map_err(ProjectError::io(sidecar))? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/state/archives/tests.rs"]
mod tests;
