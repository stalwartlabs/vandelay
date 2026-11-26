/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::mem;

use serde_json::Value;

use crate::archive::rows::{FileNodeRecord, NodeType, Subscribed};
use crate::archive::{BlobId, LocalId};
use crate::error::Error;
use crate::exchange::graph::client::Accept;
use crate::exchange::graph::error::GraphError;
use crate::import::Upserted;
use crate::logging::Counted;
use crate::sync::TypeCounts;
use crate::sync::dates::Rfc3339;
use crate::sync::diff::IdDiff;
use crate::sync::pool::Pool;
use crate::sync::tree::{DanglingParent, ParentMap};
use crate::types::ObjectType;

use super::body_weight;
use super::coordinator::{CHUNK_SIZE, GraphCoordinator};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriveFacet {
    Folder,
    File,
}

#[derive(Debug, Clone)]
struct DriveNode {
    graph_id: String,
    name: String,
    facet: DriveFacet,
    media_type: Option<String>,
    created: String,
    modified: Option<String>,
    parent_graph_id: String,
}

impl DriveNode {
    fn parse(value: &Value, parent_graph_id: &str) -> Option<DriveNode> {
        let has = |facet: &str| value.get(facet).is_some_and(|f| !f.is_null());
        let facet = if has("folder") {
            DriveFacet::Folder
        } else if has("file") {
            DriveFacet::File
        } else {
            return None;
        };
        let text = |key: &str| value.get(key).and_then(Value::as_str);
        Some(DriveNode {
            graph_id: text("id")?.to_owned(),
            name: text("name")?.to_owned(),
            facet,
            media_type: value
                .get("file")
                .and_then(|f| f.get("mimeType"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            created: text("createdDateTime").unwrap_or(Rfc3339::EPOCH).to_owned(),
            modified: text("lastModifiedDateTime").map(str::to_owned),
            parent_graph_id: parent_graph_id.to_owned(),
        })
    }

    fn record<'r>(&'r self, parent: Option<LocalId>, blob: Option<BlobId>) -> FileNodeRecord<'r> {
        let (node_type, media_type) = match self.facet {
            DriveFacet::Folder => (NodeType::Directory, None),
            DriveFacet::File => (NodeType::File, self.media_type.as_deref()),
        };
        FileNodeRecord {
            parent,
            node_type,
            blob,
            target: None,
            name: &self.name,
            media_type,
            created: &self.created,
            modified: self.modified.as_deref(),
            subscribed: Subscribed::Yes,
            role: None,
            executable: false,
        }
    }
}

impl GraphCoordinator<'_> {
    pub fn reconcile_files(&self, counts: &mut TypeCounts) -> Result<(), Error> {
        let root_id = match self.drive_root_id() {
            Ok(Some(root_id)) => root_id,
            Ok(None) => {
                self.options.logger.warn(format_args!(
                    "no OneDrive drive for this account; files skipped"
                ));
                return Ok(());
            }
            Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
            Err(e) => {
                counts.failed += 1;
                self.options
                    .logger
                    .warn(format_args!("OneDrive lookup failed: {e}"));
                return Ok(());
            }
        };
        let nodes = match self.enumerate_drive(root_id) {
            Ok(nodes) => nodes,
            Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
            Err(e) => {
                counts.failed += 1;
                self.options
                    .logger
                    .warn(format_args!("OneDrive enumeration failed: {e}"));
                return Ok(());
            }
        };
        self.options.logger.progress(format_args!(
            "Found {} in OneDrive",
            Counted::new(nodes.len() as u64, "item", "items")
        ));

        let local = self.known(ObjectType::FileNode)?;
        let (mut folders, files): (Vec<DriveNode>, Vec<DriveNode>) = nodes
            .into_iter()
            .partition(|node| node.facet == DriveFacet::Folder);
        let mut tree = ParentMap::with_capacity(DanglingParent::Counts, folders.len());
        tree.extend(
            folders
                .iter()
                .map(|node| (node.graph_id.clone(), Some(node.parent_graph_id.clone()))),
        );
        tree.parents_first(&mut folders, |node| &node.graph_id);

        let mut by_graph_id: HashMap<&str, LocalId> = HashMap::with_capacity(folders.len());
        for node in &folders {
            let parent = by_graph_id.get(node.parent_graph_id.as_str()).copied();
            let mut staged = TypeCounts::default();
            let tx = self.store.begin()?;
            let store = tx.store();
            let record = node.record(parent, None);
            let id = match local.get(&node.graph_id) {
                Some(&id) => {
                    Upserted::from(store.file_nodes().update(id, &record)?)
                        .count_listed(&mut staged);
                    id
                }
                None => {
                    let id = store.file_nodes().insert(&record)?;
                    self.ids_in(store)
                        .insert(ObjectType::FileNode, &node.graph_id, id)?;
                    Upserted::Created.count_listed(&mut staged);
                    id
                }
            };
            tx.commit()?;
            self.options.serve_tap(self.store.connection());
            counts.add(&staged);
            by_graph_id.insert(&node.graph_id, id);
        }

        let wanted: Vec<_> = files
            .iter()
            .filter(|node| !local.contains_key(&node.graph_id))
            .collect();
        self.download_files(&wanted, &by_graph_id, counts)?;

        let server = folders
            .iter()
            .chain(&files)
            .map(|node| node.graph_id.clone());
        let mut vanished = IdDiff::compute(server, &local).vanished;
        self.parents(ObjectType::FileNode)?
            .children_first(&mut vanished, |(_, id)| id);
        self.sweep(ObjectType::FileNode, &vanished, counts)
    }

    fn drive_root_id(&self) -> Result<Option<String>, GraphError> {
        let mut value = match self.client.get_json(&self.endpoints.drive_root()) {
            Ok(value) => value,
            Err(
                e @ (GraphError::RetriesExhausted(_)
                | GraphError::StatusExhausted { .. }
                | GraphError::Transport(_)
                | GraphError::Connect(_)
                | GraphError::Cancelled(_)),
            ) => return Err(e),
            Err(_) => return Ok(None),
        };
        Ok(match value.get_mut("id").map(Value::take) {
            Some(Value::String(id)) => Some(id),
            _ => None,
        })
    }

    fn enumerate_drive(&self, root_id: String) -> Result<Vec<DriveNode>, GraphError> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([root_id.clone()]);
        let mut frontier = vec![root_id];
        while let Some(parent) = frontier.pop() {
            let url = self.endpoints.drive_children(&parent, self.top);
            for child in self.client.collect_all_values(&url, &[])? {
                let Some(node) = DriveNode::parse(&child, &parent) else {
                    continue;
                };
                if !seen.insert(node.graph_id.clone()) {
                    continue;
                }
                if node.facet == DriveFacet::Folder {
                    frontier.push(node.graph_id.clone());
                }
                out.push(node);
            }
        }
        Ok(out)
    }

    fn download_files(
        &self,
        nodes: &[&DriveNode],
        by_graph_id: &HashMap<&str, LocalId>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        if nodes.is_empty() {
            return Ok(());
        }
        let node_by_id: HashMap<&str, &DriveNode> = nodes
            .iter()
            .map(|node| (node.graph_id.as_str(), *node))
            .collect();
        let client = self.client.clone();
        let endpoints = self.endpoints.clone();
        let pool: Pool<String, (String, Result<Vec<u8>, GraphError>)> =
            Pool::new(self.workers, self.client.cancel(), move |id: String| {
                let result = client
                    .get_with_prefer(&endpoints.drive_item_content(&id), Accept::Binary, &[])
                    .map(|response| response.body);
                (id, result)
            })
            .metered(
                &self.options.logger,
                ObjectType::FileNode.into(),
                body_weight,
            );
        self.options
            .logger
            .progress_start(ObjectType::FileNode.into(), Some(nodes.len() as u64));
        for node in nodes {
            pool.submit(node.graph_id.clone());
        }

        let mut batch = None;
        let mut staged = TypeCounts::default();
        let mut in_batch = 0usize;
        for _ in 0..nodes.len() {
            let Ok((graph_id, result)) = pool.recv() else {
                break;
            };
            let Some(node) = node_by_id.get(graph_id.as_str()).copied() else {
                continue;
            };
            let bytes = match result {
                Ok(bytes) => bytes,
                Err(GraphError::Vanished) => {
                    counts.skipped += 1;
                    continue;
                }
                Err(GraphError::Cancelled(_)) => continue,
                Err(e) => {
                    counts.failed += 1;
                    self.options.logger.warn(format_args!(
                        "OneDrive item {graph_id} download failed: {e}"
                    ));
                    continue;
                }
            };
            let tx = match batch.take() {
                Some(tx) => tx,
                None => self.store.begin()?,
            };
            let store = tx.store();
            let parent = by_graph_id.get(node.parent_graph_id.as_str()).copied();
            let blob = store.blobs().intern(&bytes)?;
            let id = store
                .file_nodes()
                .insert(&node.record(parent, Some(blob)))?;
            self.ids_in(store)
                .insert(ObjectType::FileNode, &node.graph_id, id)?;
            Upserted::Created.count(&mut staged);
            in_batch += 1;
            if in_batch >= CHUNK_SIZE {
                tx.commit()?;
                self.options.serve_tap(self.store.connection());
                counts.add(&mem::take(&mut staged));
                in_batch = 0;
            } else {
                batch = Some(tx);
            }
        }
        if let Some(tx) = batch {
            tx.commit()?;
            self.options.serve_tap(self.store.connection());
            counts.add(&staged);
        }
        self.options.cancel.check()?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/graph/files/tests.rs"]
mod tests;
