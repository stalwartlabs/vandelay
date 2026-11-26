/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, OptionalExtension, Transaction};
use time::OffsetDateTime;

use super::error::ActionError;
use crate::jobs::{AccountId, CutoverMode};
use crate::project::ProjectError;

macro_rules! account_in {
    ($domain:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM (SELECT p.address AS a UNION ALL SELECT value FROM json_each(p.aliases)) \
             WHERE lower(substr(a, instr(a, '@') + 1)) IN (SELECT lower(",
            $domain,
            ".source) UNION ALL SELECT lower(value) FROM json_each(",
            $domain,
            ".aliases)))"
        )
    };
}

pub(crate) use account_in;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Domain {
    pub id: i64,
    pub mx_confirmed: bool,
}

impl Domain {
    pub fn find(tx: &Connection, name: &str) -> Result<Domain, ActionError> {
        tx.prepare_cached(
            "SELECT id, mx_confirmed_at IS NOT NULL FROM domains WHERE lower(source) = lower(?1)",
        )
        .and_then(|mut select| {
            select
                .query_row([name], |row| {
                    Ok(Domain {
                        id: row.get(0)?,
                        mx_confirmed: row.get(1)?,
                    })
                })
                .optional()
        })
        .map_err(ProjectError::from)?
        .ok_or_else(|| ActionError::UnknownDomain(name.into()))
    }

    pub fn accounts(self, tx: &Transaction<'_>) -> Result<Vec<AccountId>, ProjectError> {
        let mut select = tx.prepare_cached(concat!(
            "SELECT c.id FROM domains d, accounts c JOIN principals p ON p.id = c.principal \
                 WHERE d.id = ?1 AND c.mode = ?2 AND ",
            account_in!("d"),
            " ORDER BY c.last_delta_at IS NOT NULL, c.last_delta_at, c.id"
        ))?;
        let rows = select.query_map((self.id, CutoverMode::Domain.as_str()), |row| {
            row.get(0).map(AccountId::new)
        })?;
        rows.map(|row| row.map_err(ProjectError::from)).collect()
    }

    pub fn confirm_mx(self, tx: &Transaction<'_>, at: OffsetDateTime) -> Result<(), ProjectError> {
        tx.prepare_cached(
            "UPDATE domains SET mx_confirmed_at = ifnull(mx_confirmed_at, ?2) WHERE id = ?1",
        )?
        .execute((self.id, at.unix_timestamp()))?;
        Ok(())
    }
}
