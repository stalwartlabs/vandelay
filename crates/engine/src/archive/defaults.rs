/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::archive::{LocalId, Store};
use crate::types::ObjectType;

macro_rules! default_taken {
    ($table:literal) => {
        concat!(
            "SELECT EXISTS(SELECT 1 FROM ",
            $table,
            " WHERE is_default = 1 AND (?1 IS NULL OR id != ?1))"
        )
    };
}

impl Store<'_> {
    pub fn unique_default(
        self,
        ty: ObjectType,
        is_default: bool,
        exclude: Option<LocalId>,
    ) -> rusqlite::Result<bool> {
        if !is_default {
            return Ok(false);
        }
        let sql = match ty {
            ObjectType::AddressBook => default_taken!("address_books"),
            ObjectType::Calendar => default_taken!("calendars"),
            ObjectType::ParticipantIdentity => default_taken!("participant_identities"),
            _ => return Ok(false),
        };
        let taken: bool = self.conn.query_row(sql, [exclude], |row| row.get(0))?;
        Ok(!taken)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/archive/defaults/tests.rs"]
mod tests;
