/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;

use rusqlite::params;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};

use super::{FileNodes, Subscribed, Write};
use crate::archive::{BlobId, LocalId};

const MAX_RESTRICTED_NAME: usize = 127;

#[derive(Debug, Clone, Copy)]
pub struct MediaType<'a>(pub &'a str);

impl<'a> MediaType<'a> {
    pub fn essence(self) -> Option<Cow<'a, str>> {
        let essence = self
            .0
            .split_once(';')
            .map_or(self.0, |(essence, _)| essence)
            .trim_ascii();
        let (top, sub) = essence.split_once('/')?;
        if !MediaType::is_restricted_name(top) || !MediaType::is_restricted_name(sub) {
            None
        } else if essence.bytes().any(|b| b.is_ascii_uppercase()) {
            Some(Cow::Owned(essence.to_ascii_lowercase()))
        } else {
            Some(Cow::Borrowed(essence))
        }
    }

    pub fn into_essence(raw: String) -> Option<String> {
        let changed = match MediaType(&raw).essence()? {
            Cow::Borrowed(essence) if essence.len() == raw.len() => None,
            essence => Some(essence.into_owned()),
        };
        Some(changed.unwrap_or(raw))
    }

    fn is_restricted_name(name: &str) -> bool {
        let bytes = name.as_bytes();
        bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.len() <= MAX_RESTRICTED_NAME
            && bytes.iter().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#' | b'$' | b'&' | b'-' | b'^' | b'_' | b'.' | b'+'
                    )
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeType {
    File,
    Directory,
    SymLink,
}

impl NodeType {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeType::File => "file",
            NodeType::Directory => "directory",
            NodeType::SymLink => "symlink",
        }
    }

    pub fn parse(name: &str) -> Option<NodeType> {
        hashify::map!(
            name.as_bytes(),
            NodeType,
            "file" => NodeType::File,
            "directory" => NodeType::Directory,
            "symlink" => NodeType::SymLink,
        )
        .copied()
    }
}

impl ToSql for NodeType {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.as_str()))
    }
}

impl FromSql for NodeType {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        NodeType::parse(value.as_str()?).ok_or(FromSqlError::InvalidType)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FileNodeRecord<'r> {
    pub parent: Option<LocalId>,
    pub node_type: NodeType,
    pub blob: Option<BlobId>,
    pub target: Option<&'r str>,
    pub name: &'r str,
    pub media_type: Option<&'r str>,
    pub created: &'r str,
    pub modified: Option<&'r str>,
    pub subscribed: Subscribed,
    pub role: Option<&'r str>,
    pub executable: bool,
}

impl FileNodes<'_> {
    pub fn insert(&self, f: &FileNodeRecord<'_>) -> rusqlite::Result<LocalId> {
        let media_type = f.media_type.and_then(|m| MediaType(m).essence());
        self.conn.execute(
            "INSERT INTO file_nodes (parent_id, node_type, blob_id, target, name, media_type,
                created, modified, is_subscribed, role, executable)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                f.parent,
                f.node_type,
                f.blob,
                f.target,
                f.name,
                media_type.as_deref(),
                f.created,
                f.modified,
                f.subscribed,
                f.role,
                f.executable
            ],
        )?;
        Ok(LocalId(self.conn.last_insert_rowid()))
    }

    pub fn update(&self, id: LocalId, f: &FileNodeRecord<'_>) -> rusqlite::Result<Write> {
        let media_type = f.media_type.and_then(|m| MediaType(m).essence());
        self.conn
            .execute(
                "UPDATE file_nodes SET parent_id = ?1, node_type = ?2, blob_id = ?3, target = ?4,
                    name = ?5, media_type = ?6, created = ?7, modified = ?8, is_subscribed = ?9,
                    role = ?10, executable = ?11
                 WHERE id = ?12 AND (parent_id IS NOT ?1 OR node_type IS NOT ?2 OR blob_id IS NOT ?3
                    OR target IS NOT ?4 OR name IS NOT ?5 OR media_type IS NOT ?6
                    OR created IS NOT ?7 OR modified IS NOT ?8 OR is_subscribed IS NOT ?9
                    OR role IS NOT ?10 OR executable IS NOT ?11)",
                params![
                    f.parent,
                    f.node_type,
                    f.blob,
                    f.target,
                    f.name,
                    media_type.as_deref(),
                    f.created,
                    f.modified,
                    f.subscribed,
                    f.role,
                    f.executable,
                    id
                ],
            )
            .map(Write::from_rows)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/rows/file_nodes/tests.rs"]
mod tests;
