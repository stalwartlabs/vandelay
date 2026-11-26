/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{OptionalExtension, params};

use super::{Emails, LocalIdArray, Write};
use crate::archive::{BlobId, LocalId};

const EMPTY_MATCH: &str = "{}";

#[derive(Debug, Clone, Copy)]
pub struct EmailRecord<'r> {
    pub blob: BlobId,
    pub received_at: &'r str,
    pub mailboxes: &'r [LocalId],
    pub keywords: &'r str,
    pub message_match: Option<&'r str>,
}

impl Emails<'_> {
    pub fn insert(&self, e: &EmailRecord<'_>) -> rusqlite::Result<LocalId> {
        self.conn.execute(
            "INSERT INTO emails (blob_id, received_at, mailbox_ids, keywords, message_match)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                e.blob,
                e.received_at,
                LocalIdArray(e.mailboxes),
                e.keywords,
                e.message_match.unwrap_or(EMPTY_MATCH)
            ],
        )?;
        Ok(LocalId(self.conn.last_insert_rowid()))
    }

    pub fn update(&self, id: LocalId, e: &EmailRecord<'_>) -> rusqlite::Result<Write> {
        self.conn
            .prepare_cached(
                "UPDATE emails SET blob_id = ?1, received_at = ?2, mailbox_ids = ?3, keywords = ?4,
                    message_match = ?5
                 WHERE id = ?6 AND (blob_id IS NOT ?1 OR received_at IS NOT ?2
                    OR mailbox_ids IS NOT ?3 OR keywords IS NOT ?4 OR message_match IS NOT ?5)",
            )?
            .execute(params![
                e.blob,
                e.received_at,
                LocalIdArray(e.mailboxes),
                e.keywords,
                e.message_match.unwrap_or(EMPTY_MATCH),
                id
            ])
            .map(Write::from_rows)
    }

    pub fn update_placement(
        &self,
        id: LocalId,
        mailboxes: &[LocalId],
        keywords: &str,
    ) -> rusqlite::Result<Write> {
        self.conn
            .execute(
                "UPDATE emails SET mailbox_ids = ?1, keywords = ?2
                 WHERE id = ?3 AND (mailbox_ids IS NOT ?1 OR keywords IS NOT ?2)",
                params![LocalIdArray(mailboxes), keywords, id],
            )
            .map(Write::from_rows)
    }
}

impl Emails<'_> {
    pub fn keywords(&self, id: LocalId) -> rusqlite::Result<Option<(BlobId, String)>> {
        self.conn
            .prepare_cached("SELECT blob_id, keywords FROM emails WHERE id = ?1")?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
    }

    pub fn update_keywords(&self, id: LocalId, keywords: &str) -> rusqlite::Result<Write> {
        self.conn
            .prepare_cached("UPDATE emails SET keywords = ?1 WHERE id = ?2 AND keywords IS NOT ?1")?
            .execute(params![keywords, id])
            .map(Write::from_rows)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/rows/emails/tests.rs"]
mod tests;
