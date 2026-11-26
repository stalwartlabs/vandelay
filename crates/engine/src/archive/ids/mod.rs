/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod dav;
pub mod ews;
pub mod gmail;
pub mod google;
pub mod graph;
pub mod imap;
pub mod jmap;
pub mod maildir;
pub mod settings;
pub mod sieve;
pub mod takeout;
pub mod zimbra;

use crate::types::ObjectType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeColumn {
    JmapName,
    Token,
}

impl TypeColumn {
    pub fn encode(self, ty: ObjectType) -> &'static str {
        match self {
            TypeColumn::JmapName => ty.jmap_name(),
            TypeColumn::Token => ty.token(),
        }
    }
}

macro_rules! flat_id_table {
    ($name:ident, $accessor:ident, $table:literal, $ext:literal, $type_column:expr, $insert:literal) => {
        #[derive(Clone, Copy)]
        pub struct $name<'a> {
            conn: &'a rusqlite::Connection,
            source: $crate::archive::SourceId,
        }

        impl<'a> $crate::archive::Store<'a> {
            pub fn $accessor(self, source: $crate::archive::SourceId) -> $name<'a> {
                $name {
                    conn: self.connection(),
                    source,
                }
            }
        }

        impl $name<'_> {
            const TYPE_COLUMN: $crate::archive::ids::TypeColumn = $type_column;

            pub fn insert(
                &self,
                ty: $crate::types::ObjectType,
                ext: &str,
                local: $crate::archive::LocalId,
            ) -> rusqlite::Result<()> {
                self.conn.execute(
                    concat!(
                        $insert,
                        " INTO ",
                        $table,
                        " (source_id, type_name, ",
                        $ext,
                        ", local_id) VALUES (?1, ?2, ?3, ?4)"
                    ),
                    rusqlite::params![self.source, Self::TYPE_COLUMN.encode(ty), ext, local],
                )?;
                Ok(())
            }

            pub fn local_id(
                &self,
                ty: $crate::types::ObjectType,
                ext: &str,
            ) -> rusqlite::Result<Option<$crate::archive::LocalId>> {
                rusqlite::OptionalExtension::optional(self.conn.query_row(
                    concat!(
                        "SELECT local_id FROM ",
                        $table,
                        " WHERE source_id = ?1 AND type_name = ?2 AND ",
                        $ext,
                        " = ?3"
                    ),
                    rusqlite::params![self.source, Self::TYPE_COLUMN.encode(ty), ext],
                    |row| row.get(0),
                ))
            }

            pub fn all(
                &self,
                ty: $crate::types::ObjectType,
            ) -> rusqlite::Result<std::collections::HashMap<String, $crate::archive::LocalId>> {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT ",
                    $ext,
                    ", local_id FROM ",
                    $table,
                    " WHERE source_id = ?1 AND type_name = ?2"
                ))?;
                let rows = stmt.query_map(
                    rusqlite::params![self.source, Self::TYPE_COLUMN.encode(ty)],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                rows.collect()
            }

            pub fn delete(&self, ty: $crate::types::ObjectType, ext: &str) -> rusqlite::Result<()> {
                self.conn.execute(
                    concat!(
                        "DELETE FROM ",
                        $table,
                        " WHERE source_id = ?1 AND type_name = ?2 AND ",
                        $ext,
                        " = ?3"
                    ),
                    rusqlite::params![self.source, Self::TYPE_COLUMN.encode(ty), ext],
                )?;
                Ok(())
            }
        }
    };
}

macro_rules! folder_id_table {
    (
        $name:ident,
        $accessor:ident,
        $table:literal,
        $insert:literal,
        $key:ty,
        $($col:ident: $param:ty => $owned:ty = $placeholder:literal),+
    ) => {
        #[derive(Clone, Copy)]
        pub struct $name<'a> {
            conn: &'a rusqlite::Connection,
            source: $crate::archive::SourceId,
        }

        impl<'a> $crate::archive::Store<'a> {
            pub fn $accessor(self, source: $crate::archive::SourceId) -> $name<'a> {
                $name {
                    conn: self.connection(),
                    source,
                }
            }
        }

        impl $name<'_> {
            const FOLDER: &'static str = $crate::types::ObjectType::Mailbox.token();
            const ITEM: &'static str = $crate::types::ObjectType::Email.token();

            pub fn insert_folder(
                &self,
                folder: &str,
                local: $crate::archive::LocalId,
            ) -> rusqlite::Result<()> {
                self.conn.execute(
                    concat!(
                        $insert, " INTO ", $table,
                        " (source_id, type_name, folder, ", $(stringify!($col), ", ",)+
                        "local_id) VALUES (?1, ?2, ?3, ", $($placeholder, ", ",)+ "?4)"
                    ),
                    rusqlite::params![self.source, Self::FOLDER, folder, local],
                )?;
                Ok(())
            }

            pub fn insert_item(
                &self,
                folder: &str,
                $($col: $param,)+
                local: $crate::archive::LocalId,
            ) -> rusqlite::Result<()> {
                self.conn.prepare_cached(
                    concat!(
                        $insert, " INTO ", $table,
                        " (source_id, type_name, folder, ", $(stringify!($col), ", ",)+
                        "local_id) VALUES (:source, :type, :folder, ",
                        $(":", stringify!($col), ", ",)+ ":local)"
                    ),
                )?.execute(&[
                        (":source", &self.source as &dyn rusqlite::ToSql),
                        (":type", &Self::ITEM),
                        (":folder", &folder),
                        $((concat!(":", stringify!($col)), &$col),)+
                        (":local", &local),
                    ][..])?;
                Ok(())
            }

            pub fn folder_id(
                &self,
                folder: &str,
            ) -> rusqlite::Result<Option<$crate::archive::LocalId>> {
                rusqlite::OptionalExtension::optional(self.conn.query_row(
                    concat!(
                        "SELECT local_id FROM ", $table,
                        " WHERE source_id = ?1 AND type_name = ?2 AND folder = ?3",
                        $(" AND ", stringify!($col), " = ", $placeholder,)+
                    ),
                    rusqlite::params![self.source, Self::FOLDER, folder],
                    |row| row.get(0),
                ))
            }

            pub fn item_id(
                &self,
                folder: &str,
                $($col: $param,)+
            ) -> rusqlite::Result<Option<$crate::archive::LocalId>> {
                rusqlite::OptionalExtension::optional(self.conn.prepare_cached(
                    concat!(
                        "SELECT local_id FROM ", $table,
                        " WHERE source_id = :source AND type_name = :type AND folder = :folder",
                        $(" AND ", stringify!($col), " = :", stringify!($col),)+
                    ),
                )?.query_row(&[
                        (":source", &self.source as &dyn rusqlite::ToSql),
                        (":type", &Self::ITEM),
                        (":folder", &folder),
                        $((concat!(":", stringify!($col)), &$col),)+
                    ][..],
                    |row| row.get(0),
                ))
            }

            pub fn folders(
                &self,
            ) -> rusqlite::Result<std::collections::HashMap<String, $crate::archive::LocalId>> {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT folder, local_id FROM ", $table,
                    " WHERE source_id = ?1 AND type_name = ?2",
                    $(" AND ", stringify!($col), " = ", $placeholder,)+
                ))?;
                let rows = stmt.query_map(rusqlite::params![self.source, Self::FOLDER], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
                rows.collect()
            }

            pub fn items_in(
                &self,
                folder: &str,
            ) -> rusqlite::Result<std::collections::HashMap<$key, $crate::archive::LocalId>> {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT ", $(stringify!($col), ", ",)+ "local_id FROM ", $table,
                    " WHERE source_id = ?1 AND type_name = ?2 AND folder = ?3"
                ))?;
                let rows = stmt.query_map(
                    rusqlite::params![self.source, Self::ITEM, folder],
                    |row| {
                        Ok((
                            ($(row.get::<_, $owned>(stringify!($col))?),+),
                            row.get("local_id")?,
                        ))
                    },
                )?;
                rows.collect()
            }

            pub fn delete_folder(&self, folder: &str) -> rusqlite::Result<()> {
                self.conn.execute(
                    concat!(
                        "DELETE FROM ", $table,
                        " WHERE source_id = ?1 AND type_name = ?2 AND folder = ?3",
                        $(" AND ", stringify!($col), " = ", $placeholder,)+
                    ),
                    rusqlite::params![self.source, Self::FOLDER, folder],
                )?;
                Ok(())
            }

            pub fn delete_item(&self, folder: &str, $($col: $param,)+) -> rusqlite::Result<()> {
                self.conn.prepare_cached(
                    concat!(
                        "DELETE FROM ", $table,
                        " WHERE source_id = :source AND type_name = :type AND folder = :folder",
                        $(" AND ", stringify!($col), " = :", stringify!($col),)+
                    ),
                )?.execute(&[
                    (":source", &self.source as &dyn rusqlite::ToSql),
                    (":type", &Self::ITEM),
                    (":folder", &folder),
                    $((concat!(":", stringify!($col)), &$col),)+
                ][..])?;
                Ok(())
            }

            pub fn delete_items_in(&self, folder: &str) -> rusqlite::Result<usize> {
                self.conn.execute(
                    concat!(
                        "DELETE FROM ", $table,
                        " WHERE source_id = ?1 AND type_name = ?2 AND folder = ?3"
                    ),
                    rusqlite::params![self.source, Self::ITEM, folder],
                )
            }

            pub fn folders_with_items(
                &self,
            ) -> rusqlite::Result<std::collections::HashSet<String>> {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT DISTINCT folder FROM ", $table,
                    " WHERE source_id = ?1 AND type_name = ?2"
                ))?;
                let rows =
                    stmt.query_map(rusqlite::params![self.source, Self::ITEM], |row| row.get(0))?;
                rows.collect()
            }
        }
    };
}

pub(crate) use flat_id_table;
pub(crate) use folder_id_table;

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/tests.rs"]
mod tests;
