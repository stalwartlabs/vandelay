/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;

use rusqlite::{OptionalExtension, params};

use super::View;
use crate::archive::rows::NodeType;
use crate::archive::{BlobId, LocalId};
use crate::error::Error;
use crate::logging::{ByteSize, Counted, Grouped, Initial, Tone};
use crate::types::ObjectType;

const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Branch {
    Middle,
    Last,
}

impl Branch {
    fn connector(self) -> &'static str {
        match self {
            Branch::Middle => "├── ",
            Branch::Last => "└── ",
        }
    }

    fn indent(self) -> &'static str {
        match self {
            Branch::Middle => "│   ",
            Branch::Last => "    ",
        }
    }
}

struct MailboxNode {
    id: LocalId,
    parent_id: Option<LocalId>,
    name: String,
    role: Option<String>,
    sort_order: i64,
    msg_count: u64,
}

struct FileNode {
    id: LocalId,
    parent_id: Option<LocalId>,
    node_type: Option<NodeType>,
    blob_id: Option<BlobId>,
    name: String,
    media_type: Option<String>,
    target: Option<String>,
    child_count: u64,
}

impl FileNode {
    fn is_directory(&self) -> bool {
        self.node_type == Some(NodeType::Directory)
    }
}

trait TreeNode {
    fn id(&self) -> LocalId;
    fn parent(&self) -> Option<LocalId>;
}

impl TreeNode for MailboxNode {
    fn id(&self) -> LocalId {
        self.id
    }

    fn parent(&self) -> Option<LocalId> {
        self.parent_id
    }
}

impl TreeNode for FileNode {
    fn id(&self) -> LocalId {
        self.id
    }

    fn parent(&self) -> Option<LocalId> {
        self.parent_id
    }
}

struct Forest<'n, N> {
    children: HashMap<Option<LocalId>, Vec<&'n N>>,
}

impl<'n, N: TreeNode> Forest<'n, N> {
    fn new(nodes: &'n [N], order: impl Fn(&&'n N, &&'n N) -> Ordering) -> Forest<'n, N> {
        let mut children: HashMap<Option<LocalId>, Vec<&'n N>> = HashMap::new();
        for n in nodes {
            children.entry(n.parent()).or_default().push(n);
        }
        for siblings in children.values_mut() {
            siblings.sort_by(&order);
        }
        Forest { children }
    }

    fn walk(
        &self,
        parent: Option<LocalId>,
        prefix: &mut String,
        visit: &mut impl FnMut(&'n N, &str, Branch) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Some((last, rest)) = self.children.get(&parent).and_then(|c| c.split_last()) else {
            return Ok(());
        };
        let siblings = rest
            .iter()
            .map(|n| (*n, Branch::Middle))
            .chain([(*last, Branch::Last)]);
        for (node, branch) in siblings {
            visit(node, prefix, branch)?;
            let len = prefix.len();
            prefix.push_str(branch.indent());
            self.walk(Some(node.id()), prefix, visit)?;
            prefix.truncate(len);
        }
        Ok(())
    }
}

impl View<'_> {
    pub(super) fn write_mailboxes(self, out: &mut impl Write) -> Result<(), Error> {
        let styled = self.styled;
        let nodes = self.mailboxes()?;
        self.tree_header(out, ObjectType::Mailbox, nodes.len())?;
        if nodes.is_empty() {
            return Ok(());
        }
        let forest = Forest::new(&nodes, |a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut meta = String::new();
        forest.walk(None, &mut String::new(), &mut |node, prefix, branch| {
            meta.clear();
            let messages = Counted::new(node.msg_count, "message", "messages");
            let _ = match &node.role {
                Some(role) => write!(meta, "({role}, {messages})"),
                None => write!(meta, "({messages})"),
            };
            writeln!(
                out,
                "{}{}  {}",
                styled.paint(Tone::Dim, format_args!("{prefix}{}", branch.connector())),
                node.name,
                styled.paint(Tone::Dim, &meta)
            )?;
            Ok(())
        })
    }

    pub(super) fn write_file_nodes(self, out: &mut impl Write) -> Result<(), Error> {
        let styled = self.styled;
        let nodes = self.file_nodes()?;
        self.tree_header(out, ObjectType::FileNode, nodes.len())?;
        if nodes.is_empty() {
            return Ok(());
        }
        let forest = Forest::new(&nodes, |a, b| {
            (!a.is_directory())
                .cmp(&!b.is_directory())
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut meta = String::new();
        forest.walk(None, &mut String::new(), &mut |node, prefix, branch| {
            meta.clear();
            match node.node_type {
                Some(NodeType::Directory) => {
                    let _ = write!(
                        meta,
                        "({})",
                        Counted::new(node.child_count, "item", "items")
                    );
                }
                Some(NodeType::SymLink) => {
                    let _ = write!(meta, "-> {}", node.target.as_deref().unwrap_or("?"));
                }
                Some(NodeType::File) | None => {
                    let media = node.media_type.as_deref().unwrap_or(DEFAULT_MEDIA_TYPE);
                    let _ = match node.blob_id.map(|b| self.blob_len(b)).transpose()? {
                        Some(Some(len)) => write!(meta, "({media}, {})", ByteSize(len)),
                        Some(None) => write!(meta, "({media}, missing content)"),
                        None => write!(meta, "({media}, no content)"),
                    };
                }
            }
            let slash = if node.is_directory() { "/" } else { "" };
            writeln!(
                out,
                "{}{}{slash}  {}",
                styled.paint(Tone::Dim, format_args!("{prefix}{}", branch.connector())),
                node.name,
                styled.paint(Tone::Dim, &meta)
            )?;
            Ok(())
        })
    }

    fn tree_header(self, out: &mut impl Write, ty: ObjectType, n: usize) -> Result<(), Error> {
        writeln!(
            out,
            "{}  ({})",
            self.styled.paint(Tone::Title, ty.label()),
            Grouped(n as u64)
        )?;
        if n == 0 {
            writeln!(
                out,
                "{}",
                self.styled.paint(
                    Tone::Dim,
                    format_args!("No {} in the archive", Initial::Lower(ty.label()))
                )
            )?;
        }
        Ok(())
    }

    fn blob_len(self, blob: BlobId) -> Result<Option<u64>, Error> {
        Ok(self
            .conn
            .prepare_cached("SELECT length(data) FROM blobs WHERE id = ?1")?
            .query_row(params![blob], |r| r.get::<_, i64>(0))
            .optional()?
            .map(|len| len.max(0) as u64))
    }

    fn mailboxes(self) -> Result<Vec<MailboxNode>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.parent_id, m.name, m.role, m.sort_order,
                    (SELECT COUNT(*) FROM emails e
                     WHERE EXISTS (SELECT 1 FROM json_each(e.mailbox_ids) j
                                    WHERE CAST(j.value AS INTEGER) = m.id))
               FROM mailboxes m",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(MailboxNode {
                id: r.get(0)?,
                parent_id: r.get(1)?,
                name: r.get(2)?,
                role: r.get(3)?,
                sort_order: r.get(4)?,
                msg_count: r.get::<_, i64>(5)? as u64,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn file_nodes(self) -> Result<Vec<FileNode>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.parent_id, f.node_type, f.blob_id, f.name, f.media_type, f.target,
                    (SELECT COUNT(*) FROM file_nodes c WHERE c.parent_id = f.id)
               FROM file_nodes f",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(FileNode {
                id: r.get(0)?,
                parent_id: r.get(1)?,
                node_type: NodeType::parse(r.get_ref(2)?.as_str()?),
                blob_id: r.get(3)?,
                name: r.get(4)?,
                media_type: r.get(5)?,
                target: r.get(6)?,
                child_count: r.get::<_, i64>(7)? as u64,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/inspect/tree/tests.rs"]
mod tests;
