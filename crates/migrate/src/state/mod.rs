/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod archives;
pub mod audit;
pub mod losses;
pub mod page;
pub mod task_end;
pub mod thread;
pub mod trash;

use std::ffi::{OsString, c_int};
use std::fs;
use std::path::Path;
use std::time::Duration;

use rusqlite::{
    Connection, DEFAULT_NAME, ErrorCode, FileControl, MAIN_DB, OpenFlags, OptionalExtension,
    Transaction, TransactionBehavior,
};
use time::OffsetDateTime;

use crate::plan::{Plan, Scope};
use crate::project::ProjectError;
use crate::project::id::ProjectId;

pub use self::thread::{StateHandle, StateThread};

pub const FORMAT_VERSION: u32 = 1;
const SCHEMA_SQL: &str = include_str!("schema.sql");
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const WAL_FILES: [&str; 2] = ["-wal", "-shm"];
const WAL_SIZE_LIMIT: i64 = 64 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub format_version: u32,
    pub project_id: ProjectId,
    pub scope: Scope,
    pub created_at: OffsetDateTime,
}

#[derive(Debug)]
pub struct StateStore {
    conn: Connection,
    meta: Meta,
}

impl StateStore {
    pub fn create(path: &Path, scope: Scope) -> Result<StateStore, ProjectError> {
        StateStore::open_with(path, Some(scope))
    }

    pub fn open(path: &Path) -> Result<StateStore, ProjectError> {
        StateStore::open_with(path, None)
    }

    fn open_with(path: &Path, create: Option<Scope>) -> Result<StateStore, ProjectError> {
        let flags = match create {
            Some(_) => OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            None => OpenFlags::SQLITE_OPEN_READ_WRITE,
        };
        let mut conn = open_existing(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        keep_wal_files(&conn)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let meta = match (Meta::read(&tx)?, create) {
            (Some(meta), create) => {
                let meta = meta.checked()?;
                if let Some(scope) = create {
                    scope.matches_project(meta.scope)?;
                }
                meta
            }
            (None, Some(scope)) => Meta::create(&tx, scope)?,
            (None, None) => return Err(ProjectError::StateUninitialised),
        };
        tx.commit()?;
        Ok(StateStore { conn, meta })
    }

    pub fn open_read_only(path: &Path) -> Result<(Connection, Meta), ProjectError> {
        match fs::metadata(path) {
            Ok(file) if file.len() == 0 => return Err(ProjectError::StateUninitialised),
            Ok(_) if !wal_files_exist(path) => recreate_wal_files(path)?,
            _ => {}
        }
        let conn = open_existing(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let meta = Meta::read(&conn)?
            .ok_or(ProjectError::StateUninitialised)?
            .checked()?;
        Ok((conn, meta))
    }

    pub fn meta(&self) -> &Meta {
        &self.meta
    }

    pub fn transaction(&mut self) -> Result<Transaction<'_>, ProjectError> {
        Ok(self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    pub fn spawn(self) -> Result<(StateThread, StateHandle), ProjectError> {
        StateThread::spawn(self.conn)
    }
}

fn keep_wal_files(conn: &Connection) -> rusqlite::Result<()> {
    let mut persist: c_int = 1;
    conn.file_control(DEFAULT_NAME, FileControl::PersistWal(&mut persist))?;
    conn.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)
}

fn wal_files_exist(path: &Path) -> bool {
    WAL_FILES.iter().all(|suffix| {
        let mut file = OsString::from(path);
        file.push(suffix);
        Path::new(&file).exists()
    })
}

fn recreate_wal_files(path: &Path) -> Result<(), ProjectError> {
    let repaired = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|conn| {
        if conn.is_readonly(MAIN_DB)? {
            return Ok(false);
        }
        conn.busy_timeout(BUSY_TIMEOUT)?;
        keep_wal_files(&conn)?;
        conn.pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0))?;
        Ok(true)
    });
    match repaired {
        Ok(true) => Ok(()),
        Ok(false) => Err(ProjectError::StateFilesMissing),
        Err(error) => match error.sqlite_error_code() {
            Some(ErrorCode::CannotOpen | ErrorCode::ReadOnly | ErrorCode::PermissionDenied) => {
                Err(ProjectError::StateFilesMissing)
            }
            _ => Err(ProjectError::State(error)),
        },
    }
}

fn open_existing(path: &Path, flags: OpenFlags) -> Result<Connection, ProjectError> {
    Connection::open_with_flags(path, flags).map_err(|error| match error.sqlite_error_code() {
        Some(ErrorCode::CannotOpen) if !flags.contains(OpenFlags::SQLITE_OPEN_CREATE) => {
            ProjectError::StateUninitialised
        }
        _ => ProjectError::State(error),
    })
}

impl Meta {
    pub fn check_plan(&self, plan: &Plan) -> Result<(), ProjectError> {
        plan.scope.matches_project(self.scope)
    }

    fn read(conn: &Connection) -> Result<Option<Meta>, ProjectError> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let row = conn
            .query_row(
                "SELECT format_version, project_id, scope, created_at FROM meta WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((format_version, project_id, scope, created_at)) = row else {
            return Ok(None);
        };
        let project_id = ProjectId::parse(&project_id)
            .ok_or(ProjectError::StateMalformed { what: "project_id" })?;
        let scope = Scope::parse(&scope).ok_or(ProjectError::StateMalformed { what: "scope" })?;
        let created_at = OffsetDateTime::from_unix_timestamp(created_at)
            .map_err(|_| ProjectError::StateMalformed { what: "created_at" })?;
        Ok(Some(Meta {
            format_version,
            project_id,
            scope,
            created_at,
        }))
    }

    fn create(tx: &Transaction<'_>, scope: Scope) -> Result<Meta, ProjectError> {
        tx.execute_batch(SCHEMA_SQL)?;
        let meta = Meta {
            format_version: FORMAT_VERSION,
            project_id: ProjectId::generate()?,
            scope,
            created_at: OffsetDateTime::now_utc().truncate_to_second(),
        };
        tx.execute(
            "INSERT INTO meta (id, format_version, project_id, scope, created_at) VALUES (1, ?1, ?2, ?3, ?4)",
            (
                meta.format_version,
                meta.project_id.as_str(),
                meta.scope.as_str(),
                meta.created_at.unix_timestamp(),
            ),
        )?;
        Ok(meta)
    }

    fn checked(self) -> Result<Meta, ProjectError> {
        if self.format_version == FORMAT_VERSION {
            Ok(self)
        } else {
            Err(ProjectError::UnsupportedFormat {
                file: "state.sqlite",
                found: self.format_version,
                supported: FORMAT_VERSION,
            })
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/state/tests.rs"]
mod tests;
