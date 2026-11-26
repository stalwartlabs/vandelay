/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::hash::Hash;

use super::Exporter;
use super::target::{Maps, TargetJson};
use crate::archive::LocalId;
use crate::error::Error;
use crate::sieve::rewrite::{MANAGED_SCRIPT, MailboxMap, TargetMailbox};
use crate::sync::jmap_map::SieveRow;
use crate::types::ObjectType;

const PATH_SEPARATOR: char = '/';
const MAX_DEPTH: usize = 128;
const RENAMED_SUFFIX: &str = "-migrated";

pub(super) struct Node<'a, K> {
    pub(super) name: &'a str,
    pub(super) parent: Option<K>,
}

pub(super) fn path_of<K: Eq + Hash + Copy>(
    nodes: &HashMap<K, Node<'_, K>>,
    key: K,
) -> Option<String> {
    let mut names = Vec::new();
    let mut next = Some(key);
    while let Some(current) = next {
        if names.len() == MAX_DEPTH {
            return None;
        }
        let node = nodes.get(&current)?;
        names.push(node.name);
        next = node.parent;
    }
    let mut path = String::with_capacity(names.iter().map(|n| n.len() + 1).sum());
    for name in names.iter().rev() {
        if !path.is_empty() {
            path.push(PATH_SEPARATOR);
        }
        path.push_str(name);
    }
    Some(path)
}

impl Exporter<'_> {
    pub(super) fn sieve_mailboxes(&self, maps: &Maps) -> Result<MailboxMap, Error> {
        let mut out = MailboxMap::default();
        let targets = if maps.targets(ObjectType::Mailbox).next().is_some() {
            self.get_all(ObjectType::Mailbox)?
        } else {
            Vec::new()
        };
        let target_nodes: HashMap<&str, Node<'_, &str>> = targets
            .iter()
            .filter_map(|t| {
                let t = TargetJson(t);
                Some((
                    t.id()?,
                    Node {
                        name: t.text("name")?,
                        parent: t.text("parentId"),
                    },
                ))
            })
            .collect();

        let conn = self.store.connection();
        let mut stmt = conn
            .prepare("SELECT id, name, parent_id FROM mailboxes")
            .map_err(Error::partial)?;
        let rows: Vec<(LocalId, String, Option<LocalId>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(Error::partial)?
            .collect::<Result<_, _>>()
            .map_err(Error::partial)?;
        let local_nodes: HashMap<LocalId, Node<'_, LocalId>> = rows
            .iter()
            .map(|(id, name, parent)| {
                (
                    *id,
                    Node {
                        name: name.as_str(),
                        parent: *parent,
                    },
                )
            })
            .collect();

        let mut stmt = conn
            .prepare("SELECT folder, local_id FROM sync_id_imap WHERE type_name = 'mailbox'")
            .map_err(Error::partial)?;
        let mut folders: HashMap<LocalId, Vec<String>> = HashMap::new();
        for row in stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, LocalId>(1)?))
            })
            .map_err(Error::partial)?
        {
            let (folder, local) = row.map_err(Error::partial)?;
            folders.entry(local).or_default().push(folder);
        }

        let mut stmt = conn
            .prepare("SELECT jmap_id, local_id FROM sync_id_jmap WHERE type_name = ?1")
            .map_err(Error::partial)?;
        let mut source_ids: HashMap<LocalId, Vec<String>> = HashMap::new();
        for row in stmt
            .query_map([ObjectType::Mailbox.jmap_name()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, LocalId>(1)?))
            })
            .map_err(Error::partial)?
        {
            let (source_id, local) = row.map_err(Error::partial)?;
            source_ids.entry(local).or_default().push(source_id);
        }

        for (id, _, _) in &rows {
            let target = maps.get(ObjectType::Mailbox, *id).and_then(|target_id| {
                Some(TargetMailbox {
                    id: target_id.clone(),
                    path: path_of(&target_nodes, target_id.0.as_str())?.into(),
                })
            });
            for source_id in source_ids.remove(id).into_iter().flatten() {
                out.insert_source_id(source_id, target.clone());
            }
            let names = folders
                .remove(id)
                .into_iter()
                .flatten()
                .chain(path_of(&local_nodes, *id));
            match target {
                Some(target) => {
                    for name in names {
                        out.insert(name, target.clone());
                    }
                }
                None => {
                    for name in names {
                        out.insert_unmapped(name);
                    }
                }
            }
        }
        Ok(out)
    }
}

pub(super) fn reserved_renames(locals: &[(LocalId, SieveRow)]) -> Vec<(Box<str>, Box<str>)> {
    let mut reserved: Vec<(LocalId, &str)> = locals
        .iter()
        .filter_map(|(id, row)| {
            row.name
                .as_deref()
                .filter(|name| name.eq_ignore_ascii_case(MANAGED_SCRIPT))
                .map(|name| (*id, name))
        })
        .collect();
    if reserved.is_empty() {
        return Vec::new();
    }
    reserved.sort_unstable_by_key(|(id, _)| *id);
    let mut taken: HashSet<String> = locals
        .iter()
        .filter_map(|(_, row)| row.name.as_deref().map(str::to_lowercase))
        .collect();
    let mut renames = Vec::with_capacity(reserved.len());
    for (_, name) in reserved {
        let renamed = migrated_name(name, |candidate| !taken.insert(candidate.to_lowercase()));
        renames.push((Box::from(name), renamed.into_boxed_str()));
    }
    renames
}

pub(super) fn migrated_name(name: &str, mut is_taken: impl FnMut(&str) -> bool) -> String {
    let mut candidate = format!("{name}{RENAMED_SUFFIX}");
    let mut n = 2u32;
    while is_taken(&candidate) {
        candidate.clear();
        let _ = write!(candidate, "{name}{RENAMED_SUFFIX}-{n}");
        n += 1;
    }
    candidate
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/export/sieve_map/tests.rs"]
mod tests;
