/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path};

use rusqlite::{Transaction, params_from_iter};
use time::OffsetDateTime;

use crate::jobs::AccountId;
use crate::project::ProjectError;

use super::StateHandle;

const TRASH_ARCHIVES: &str = "INSERT INTO archive_trash (path, account, at) \
     SELECT path, account, ?2 FROM archives WHERE account = ?1 \
     ON CONFLICT (path) DO UPDATE SET account = excluded.account, at = excluded.at";
const TRASHED_ALL: &str = "SELECT path FROM archive_trash \
     WHERE NOT EXISTS (SELECT 1 FROM archives WHERE archives.path = archive_trash.path)";
const TRASHED_FOR: &str = "SELECT path FROM archive_trash WHERE account = ?1 \
     AND NOT EXISTS (SELECT 1 FROM archives WHERE archives.path = archive_trash.path)";
const UNTRASH: &str = "DELETE FROM archive_trash WHERE path = ?1";
pub(super) const SIDECARS: [&str; 2] = ["-wal", "-shm"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sweep {
    All,
    Account(AccountId),
}

#[derive(Debug, Default)]
pub struct Swept {
    pub removed: usize,
    pub kept: Vec<KeptArchive>,
}

#[derive(Debug)]
pub struct KeptArchive {
    pub path: Box<str>,
    pub error: io::Error,
}

impl fmt::Display for KeptArchive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "retired archive {} not deleted: {}",
            self.path, self.error
        )
    }
}

pub fn trash_archives(
    tx: &Transaction<'_>,
    account: AccountId,
    at: OffsetDateTime,
) -> Result<usize, ProjectError> {
    Ok(tx
        .prepare_cached(TRASH_ARCHIVES)?
        .execute((account.get(), at.unix_timestamp()))?)
}

pub fn retire_archives(
    tx: &Transaction<'_>,
    account: AccountId,
    at: OffsetDateTime,
) -> Result<usize, ProjectError> {
    let trashed = trash_archives(tx, account, at)?;
    tx.prepare_cached("DELETE FROM archives WHERE account = ?1")?
        .execute([account.get()])?;
    Ok(trashed)
}

pub fn sweep(state: &StateHandle, root: &Path, scope: Sweep) -> Result<Swept, ProjectError> {
    let account = match scope {
        Sweep::All => None,
        Sweep::Account(account) => Some(account.get()),
    };
    let paths = state.write(move |tx| {
        let select = match account {
            Some(_) => TRASHED_FOR,
            None => TRASHED_ALL,
        };
        Ok(tx
            .prepare_cached(select)?
            .query_map(params_from_iter(account), |row| row.get::<_, Box<str>>(0))?
            .collect::<Result<Vec<_>, _>>()?)
    })?;
    let mut swept = Swept::default();
    let mut removed = Vec::with_capacity(paths.len());
    for path in paths {
        match remove_archive(root, &path) {
            Ok(()) => removed.push(path),
            Err(error) => swept.kept.push(KeptArchive { path, error }),
        }
    }
    swept.removed = removed.len();
    if !removed.is_empty() {
        state.write(move |tx| {
            let mut delete = tx.prepare_cached(UNTRASH)?;
            for path in &removed {
                delete.execute([&**path])?;
            }
            Ok(())
        })?;
    }
    Ok(swept)
}

pub(crate) fn remove_archive(root: &Path, path: &str) -> io::Result<()> {
    let relative = Path::new(path);
    let mut components = relative.components().peekable();
    if components.peek().is_none()
        || !components.all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a path inside the project",
        ));
    }
    let file = root.join(relative);
    for suffix in SIDECARS {
        let mut sidecar = OsString::from(file.as_os_str());
        sidecar.push(suffix);
        remove_if_present(Path::new(&sidecar))?;
    }
    remove_if_present(&file)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/state/trash/tests.rs"]
mod tests;
