/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::params;

use super::{ParticipantIdentities, Write};
use crate::archive::{LocalId, Store};
use crate::types::ObjectType;

#[derive(Debug, Clone, Copy)]
pub struct ParticipantIdentityRecord<'r> {
    pub name: &'r str,
    pub calendar_address: &'r str,
    pub is_default: bool,
}

impl ParticipantIdentities<'_> {
    pub fn insert(&self, p: &ParticipantIdentityRecord<'_>) -> rusqlite::Result<LocalId> {
        let is_default = Store::new(self.conn).unique_default(
            ObjectType::ParticipantIdentity,
            p.is_default,
            None,
        )?;
        self.conn.execute(
            "INSERT INTO participant_identities (name, calendar_address, is_default)
             VALUES (?1, ?2, ?3)",
            params![p.name, p.calendar_address, is_default],
        )?;
        Ok(LocalId(self.conn.last_insert_rowid()))
    }

    pub fn update(
        &self,
        id: LocalId,
        p: &ParticipantIdentityRecord<'_>,
    ) -> rusqlite::Result<Write> {
        let is_default = Store::new(self.conn).unique_default(
            ObjectType::ParticipantIdentity,
            p.is_default,
            Some(id),
        )?;
        self.conn
            .execute(
                "UPDATE participant_identities SET name = ?1, calendar_address = ?2, is_default = ?3
                 WHERE id = ?4 AND (name IS NOT ?1 OR calendar_address IS NOT ?2
                    OR is_default IS NOT ?3)",
                params![p.name, p.calendar_address, is_default, id],
            )
            .map(Write::from_rows)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/rows/participant_identities/tests.rs"]
mod tests;
