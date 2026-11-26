/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, Transaction};
use time::OffsetDateTime;
use vandelay_connect::model::{Loss, LossKind};

use crate::jobs::AccountId;
use crate::project::ProjectError;

const CLEAR_INVENTORY: &str = "DELETE FROM losses WHERE account IS NULL";
const INSERT: &str = "INSERT INTO losses (account, category, detail, at) VALUES (?1, ?2, ?3, ?4)";
const INSERT_NEW: &str = "INSERT INTO losses (account, category, detail, at) SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (SELECT 1 FROM losses WHERE account IS ?1 AND category = ?2 AND detail = ?3)";
const SELECT: &str = "SELECT category, detail, at FROM losses WHERE account IS ?1 ORDER BY id";

pub fn replace_inventory_losses(
    tx: &Transaction<'_>,
    losses: &[Loss],
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    tx.prepare_cached(CLEAR_INVENTORY)?.execute([])?;
    insert(tx, INSERT, None, losses, at)
}

pub fn record_losses(
    tx: &Transaction<'_>,
    account: AccountId,
    losses: &[Loss],
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    insert(tx, INSERT_NEW, Some(account.get()), losses, at)
}

pub fn record_project_losses(
    tx: &Transaction<'_>,
    losses: &[Loss],
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    insert(tx, INSERT_NEW, None, losses, at)
}

fn insert(
    tx: &Transaction<'_>,
    sql: &str,
    account: Option<i64>,
    losses: &[Loss],
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    let mut insert = tx.prepare_cached(sql)?;
    let at = at.unix_timestamp();
    for loss in losses {
        insert.execute((account, loss.kind.as_str(), &*loss.detail, at))?;
    }
    Ok(())
}

pub fn losses(
    conn: &Connection,
    account: Option<AccountId>,
) -> Result<Vec<(Loss, OffsetDateTime)>, ProjectError> {
    let mut select = conn.prepare_cached(SELECT)?;
    let mut rows = select.query([account.map(AccountId::get)])?;
    let mut losses = Vec::new();
    while let Some(row) = rows.next()? {
        let category: String = row.get(0)?;
        let kind = LossKind::from_name(&category).ok_or(ProjectError::StateMalformed {
            what: "losses.category",
        })?;
        let at = OffsetDateTime::from_unix_timestamp(row.get(2)?)
            .map_err(|_| ProjectError::StateMalformed { what: "losses.at" })?;
        losses.push((
            Loss {
                kind,
                detail: row.get::<_, String>(1)?.into_boxed_str(),
            },
            at,
        ));
    }
    Ok(losses)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/state/losses/tests.rs"]
mod tests;
