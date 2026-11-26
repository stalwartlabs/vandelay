/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{OptionalExtension, params};

use super::{Mailboxes, Subscribed, Write};
use crate::archive::LocalId;

#[derive(Debug, Clone, Copy)]
pub struct MailboxRecord<'r> {
    pub name: &'r str,
    pub parent: Option<LocalId>,
    pub role: Option<MailboxRole<'r>>,
    pub sort_order: i64,
    pub subscribed: Subscribed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleOrigin {
    Source,
    Name,
    Held,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxRole<'r> {
    pub name: &'r str,
    pub origin: RoleOrigin,
}

impl<'r> MailboxRole<'r> {
    pub fn source(name: &'r str) -> Self {
        MailboxRole {
            name,
            origin: RoleOrigin::Source,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRole {
    pub id: LocalId,
    pub name: String,
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxFacts {
    pub role: Option<String>,
    pub subscribed: bool,
}

impl Mailboxes<'_> {
    pub fn facts(&self, id: LocalId) -> rusqlite::Result<Option<MailboxFacts>> {
        self.conn
            .query_row(
                "SELECT role, is_subscribed FROM mailboxes WHERE id = ?1",
                [id],
                |row| {
                    Ok(MailboxFacts {
                        role: row.get(0)?,
                        subscribed: row.get(1)?,
                    })
                },
            )
            .optional()
    }

    pub fn with_role(&self, role: &str) -> rusqlite::Result<Option<LocalId>> {
        self.conn
            .query_row(
                "SELECT id FROM mailboxes WHERE role = ?1 ORDER BY id LIMIT 1",
                [role],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn insert(&self, m: &MailboxRecord<'_>) -> rusqlite::Result<LocalId> {
        let role = self.unique_role(m.role.map(|r| r.name), None)?;
        self.conn.execute(
            "INSERT INTO mailboxes (name, parent_id, role, sort_order, is_subscribed)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![m.name, m.parent, role, m.sort_order, m.subscribed],
        )?;
        let id = LocalId(self.conn.last_insert_rowid());
        if role.is_some() && m.role.is_some_and(|r| r.origin == RoleOrigin::Name) {
            self.conn.execute(
                "INSERT INTO mailbox_named_roles (mailbox_id) VALUES (?1)",
                [id],
            )?;
        }
        Ok(id)
    }

    pub fn update(&self, id: LocalId, m: &MailboxRecord<'_>) -> rusqlite::Result<Write> {
        let wanted = match m.role {
            Some(MailboxRole {
                name,
                origin: RoleOrigin::Name | RoleOrigin::Held,
            }) => self
                .facts(id)?
                .and_then(|facts| facts.role)
                .is_some_and(|held| held == name)
                .then_some(name),
            role => role.map(|r| r.name),
        };
        let role = self.unique_role(wanted, Some(id))?;
        let written = self.conn.execute(
            "UPDATE mailboxes SET name = ?1, parent_id = ?2, role = ?3, sort_order = ?4,
                is_subscribed = ?5
             WHERE id = ?6 AND (name IS NOT ?1 OR parent_id IS NOT ?2 OR role IS NOT ?3
                OR sort_order IS NOT ?4 OR is_subscribed IS NOT ?5)",
            params![m.name, m.parent, role, m.sort_order, m.subscribed, id],
        )?;
        match (role, m.role.map(|r| r.origin)) {
            (Some(_), Some(RoleOrigin::Held)) => {}
            (Some(_), Some(RoleOrigin::Name)) => {
                self.conn.execute(
                    "INSERT OR IGNORE INTO mailbox_named_roles (mailbox_id) VALUES (?1)",
                    [id],
                )?;
            }
            _ => self.forget_named_role(id)?,
        }
        Ok(Write::from_rows(written))
    }

    pub fn named_roles(&self) -> rusqlite::Result<Vec<NamedRole>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.name, m.role FROM mailbox_named_roles n
             JOIN mailboxes m ON m.id = n.mailbox_id
             WHERE m.role IS NOT NULL
             ORDER BY m.id",
        )?;
        stmt.query_map([], |row| {
            Ok(NamedRole {
                id: row.get(0)?,
                name: row.get(1)?,
                role: row.get(2)?,
            })
        })?
        .collect()
    }

    fn forget_named_role(&self, id: LocalId) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM mailbox_named_roles WHERE mailbox_id = ?1",
            [id],
        )?;
        Ok(())
    }

    pub fn unique_role<'r>(
        &self,
        role: Option<&'r str>,
        exclude: Option<LocalId>,
    ) -> rusqlite::Result<Option<&'r str>> {
        let Some(r) = role else {
            return Ok(None);
        };
        let taken: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM mailboxes WHERE role = ?1 AND (?2 IS NULL OR id != ?2))",
            params![r, exclude],
            |row| row.get(0),
        )?;
        Ok((!taken).then_some(r))
    }

    pub fn clear_role(&self, id: LocalId) -> rusqlite::Result<Write> {
        self.forget_named_role(id)?;
        self.conn
            .execute(
                "UPDATE mailboxes SET role = NULL WHERE id = ?1 AND role IS NOT NULL",
                [id],
            )
            .map(Write::from_rows)
    }

    pub fn detach_children(&self, id: LocalId) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE mailboxes SET parent_id = NULL WHERE parent_id = ?1",
            [id],
        )
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/rows/mailboxes/tests.rs"]
mod tests;
