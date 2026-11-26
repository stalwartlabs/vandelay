/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::fs;
use std::path::Path;

use rusqlite::Connection;
use vandelay_engine::archive::state::export::RetryCounts;
use vandelay_engine::archive::{Archive, ArchiveError};

use crate::jobs::{AccountId, TaskStatus};
use crate::project::{ProjectDir, ProjectError};
use crate::runner::Leftover;
use crate::scheduler::{OPEN_ACCOUNT, open_account};
use crate::state::StateStore;

use super::Dispatcher;

const CANDIDATES: &str = concat!(
    "SELECT a.id, p.address, a.target_id, a.boundary_at IS NULL, \
     (SELECT r.path FROM archives r WHERE r.account = a.id ORDER BY r.n LIMIT 1) \
     FROM (SELECT * FROM accounts WHERE target_id IS NOT NULL AND ",
    open_account!(),
    ") a JOIN principals p ON p.id = a.principal ORDER BY a.id"
);

const RUNNING_ACCOUNTS: &str = "SELECT DISTINCT account_id FROM tasks \
     WHERE status = ?1 AND account_id IS NOT NULL ORDER BY account_id";

impl Dispatcher {
    pub(super) fn leftovers(&mut self) -> Result<Vec<Leftover>, ProjectError> {
        let (found, unread) = scan(&self.reader, self.dir.root(), &|_| true)?;
        for text in unread {
            self.warning(text);
        }
        Ok(found)
    }
}

impl Leftover {
    pub fn read(
        dir: &ProjectDir,
        touched: Option<&[AccountId]>,
    ) -> Result<(Vec<Leftover>, Vec<Box<str>>), ProjectError> {
        let (conn, _) = StateStore::open_read_only(&dir.state())?;
        let mut running = Vec::new();
        let mut select = conn.prepare_cached(RUNNING_ACCOUNTS)?;
        let mut rows = select.query([TaskStatus::Running.as_str()])?;
        while let Some(row) = rows.next()? {
            running.push(AccountId::new(row.get(0)?));
        }
        drop(rows);
        drop(select);
        let idle = |id: AccountId| {
            touched.is_none_or(|ids| ids.binary_search(&id).is_ok())
                && running.binary_search(&id).is_err()
        };
        scan(&conn, dir.root(), &idle)
    }
}

fn scan(
    reader: &Connection,
    root: &Path,
    keep: &dyn Fn(AccountId) -> bool,
) -> Result<(Vec<Leftover>, Vec<Box<str>>), ProjectError> {
    let mut found = Vec::new();
    let mut unread = Vec::new();
    let mut select = reader.prepare_cached(CANDIDATES)?;
    let mut rows = select.query(OPEN_ACCOUNT)?;
    while let Some(row) = rows.next()? {
        let account = AccountId::new(row.get(0)?);
        if !keep(account) {
            continue;
        }
        let Some(relative) = row.get::<_, Option<Box<str>>>(4)? else {
            continue;
        };
        let path = root.join(&*relative);
        if !fs::metadata(&path).is_ok_and(|file| file.len() > 0) {
            continue;
        }
        let address: Box<str> = row.get(1)?;
        let target_account_id: Box<str> = row.get(2)?;
        let counts = match retry_counts(&path, &target_account_id) {
            Ok(counts) => counts,
            Err(ArchiveError::Empty) => continue,
            Err(error) => {
                let mut text = String::new();
                let _ = write!(text, "{address}: export retries not counted: {error}");
                unread.push(text.into_boxed_str());
                continue;
            }
        };
        let before_boundary: bool = row.get(3)?;
        let items = if before_boundary {
            counts.create.saturating_add(counts.update)
        } else {
            counts.create
        };
        if items > 0 {
            found.push(Leftover {
                account,
                address,
                items,
            });
        }
    }
    Ok((found, unread))
}

fn retry_counts(path: &Path, target_account_id: &str) -> Result<RetryCounts, ArchiveError> {
    let archive = Archive::open_read_only(path)?;
    Ok(archive.store().retry_counts(target_account_id)?)
}
