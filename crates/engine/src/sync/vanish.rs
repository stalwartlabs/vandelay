/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::params;

use crate::archive::{LocalId, Store};
use crate::sync::TypeCounts;
use crate::types::ObjectType;

const SAVEPOINT: &str = "SAVEPOINT vanished_row";
const RELEASE: &str = "RELEASE vanished_row";
const ROLLBACK: &str = "ROLLBACK TO vanished_row; RELEASE vanished_row";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnRowError {
    Abort,
    Count,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Children {
    Restrict,
    DetachSurvivors,
    RefuseSubfolders,
}

#[derive(Debug)]
pub enum RowFailure<'e> {
    Sql(&'e rusqlite::Error),
    LiveChildren,
}

enum RowOutcome {
    Removed,
    LiveChildren,
}

struct Statements {
    delete: String,
    children: Option<String>,
}

#[derive(Clone, Copy)]
pub struct VanishedSweep<'a> {
    store: Store<'a>,
    on_row_error: OnRowError,
    children: Children,
}

impl<'a> VanishedSweep<'a> {
    pub fn new(
        store: Store<'a>,
        on_row_error: OnRowError,
        children: Children,
    ) -> VanishedSweep<'a> {
        VanishedSweep {
            store,
            on_row_error,
            children,
        }
    }

    pub fn run<K>(
        &self,
        ty: ObjectType,
        vanished: &[(K, LocalId)],
        counts: &mut TypeCounts,
        forget: impl FnMut(Store<'_>, &K, LocalId) -> rusqlite::Result<()>,
        report: impl FnMut(&K, LocalId, RowFailure<'_>),
    ) -> rusqlite::Result<()> {
        self.run_then(ty, vanished, counts, forget, report, |_| Ok(()))
    }

    pub fn run_then<K>(
        &self,
        ty: ObjectType,
        vanished: &[(K, LocalId)],
        counts: &mut TypeCounts,
        mut forget: impl FnMut(Store<'_>, &K, LocalId) -> rusqlite::Result<()>,
        mut report: impl FnMut(&K, LocalId, RowFailure<'_>),
        epilogue: impl FnOnce(Store<'_>) -> rusqlite::Result<()>,
    ) -> rusqlite::Result<()> {
        if vanished.is_empty() {
            return Ok(());
        }
        let table = ty.table();
        let statements = Statements {
            delete: format!("DELETE FROM {table} WHERE id = ?1"),
            children: match self.children {
                Children::Restrict => None,
                Children::DetachSurvivors => Some(format!(
                    "UPDATE {table} SET parent_id = NULL WHERE parent_id = ?1"
                )),
                Children::RefuseSubfolders => Some(format!(
                    "SELECT EXISTS (SELECT 1 FROM {table} WHERE parent_id = ?1)"
                )),
            },
        };
        let tx = self.store.begin()?;
        let store = tx.store();
        let conn = store.connection();
        for (key, id) in vanished {
            let outcome = match self.on_row_error {
                OnRowError::Abort => self.remove_row(store, &statements, key, *id, &mut forget)?,
                OnRowError::Count => {
                    conn.execute_batch(SAVEPOINT)?;
                    match self.remove_row(store, &statements, key, *id, &mut forget) {
                        Ok(outcome) => {
                            conn.execute_batch(RELEASE)?;
                            outcome
                        }
                        Err(e) => {
                            conn.execute_batch(ROLLBACK)?;
                            counts.failed += 1;
                            report(key, *id, RowFailure::Sql(&e));
                            continue;
                        }
                    }
                }
            };
            match outcome {
                RowOutcome::Removed => counts.deleted += 1,
                RowOutcome::LiveChildren => {
                    counts.failed += 1;
                    report(key, *id, RowFailure::LiveChildren);
                }
            }
        }
        epilogue(store)?;
        tx.commit()
    }

    fn remove_row<K>(
        &self,
        store: Store<'_>,
        statements: &Statements,
        key: &K,
        id: LocalId,
        forget: &mut impl FnMut(Store<'_>, &K, LocalId) -> rusqlite::Result<()>,
    ) -> rusqlite::Result<RowOutcome> {
        let conn = store.connection();
        if let Some(sql) = &statements.children {
            match self.children {
                Children::RefuseSubfolders => {
                    let live: bool = conn
                        .prepare_cached(sql)?
                        .query_row(params![id], |row| row.get(0))?;
                    if live {
                        return Ok(RowOutcome::LiveChildren);
                    }
                }
                Children::DetachSurvivors => {
                    conn.prepare_cached(sql)?.execute(params![id])?;
                }
                Children::Restrict => {}
            }
        }
        forget(store, key, id)?;
        conn.prepare_cached(&statements.delete)?
            .execute(params![id])?;
        Ok(RowOutcome::Removed)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/vanish/tests.rs"]
mod tests;
