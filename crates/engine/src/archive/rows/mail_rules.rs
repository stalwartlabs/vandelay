/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::params;

use super::{MailRules, Write};
use crate::archive::LocalId;

#[derive(Debug, Clone, Copy)]
pub struct MailRuleRecord<'r> {
    pub position: i64,
    pub name: &'r str,
    pub rule: &'r str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMailRule {
    pub id: LocalId,
    pub position: i64,
    pub name: String,
    pub rule: String,
}

impl MailRules<'_> {
    pub fn insert(&self, r: &MailRuleRecord<'_>) -> rusqlite::Result<LocalId> {
        self.conn.execute(
            "INSERT INTO mail_rules (position, name, rule) VALUES (?1, ?2, ?3)",
            params![r.position, r.name, r.rule],
        )?;
        Ok(LocalId(self.conn.last_insert_rowid()))
    }

    pub fn update(&self, id: LocalId, r: &MailRuleRecord<'_>) -> rusqlite::Result<Write> {
        self.conn
            .execute(
                "UPDATE mail_rules SET position = ?1, name = ?2, rule = ?3
                 WHERE id = ?4 AND (position IS NOT ?1 OR name IS NOT ?2 OR rule IS NOT ?3)",
                params![r.position, r.name, r.rule, id],
            )
            .map(Write::from_rows)
    }

    pub fn all(&self) -> rusqlite::Result<Vec<StoredMailRule>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, position, name, rule FROM mail_rules ORDER BY position, id")?;
        stmt.query_map([], |row| {
            Ok(StoredMailRule {
                id: row.get(0)?,
                position: row.get(1)?,
                name: row.get(2)?,
                rule: row.get(3)?,
            })
        })?
        .collect()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/rows/mail_rules/tests.rs"]
mod tests;
