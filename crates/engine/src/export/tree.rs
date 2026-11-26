/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod matcher;

use std::collections::{HashMap, HashSet};

use rusqlite::params;
use serde_json::Value;

use self::matcher::{Found, Match, Matcher, Sent};
use super::mark::{CANDIDATE, Failures, ItemError};
use super::prune::{DestroyOrder, TargetObj};
use super::sieve_map::{Node, path_of};
use super::target::{ClientId, Maps, TargetJson};
use super::uploader::Uploader;
use super::{Exporter, Plan};
use crate::archive::LocalId;
use crate::archive::rows::MediaType;
use crate::error::Error;
use crate::jmap::request::SetOutcome;
use crate::jmap::wire::JmapId;
use crate::jmap::wire::file_node::NodeKind;
use crate::jmap::wire::mailbox::Mailbox;
use crate::sync::TypeCounts;
use crate::sync::jmap_map::FileNodeRow;
use crate::sync::keys::FoldedName;
use crate::types::ObjectType;

const TARGET_PROPS: [&str; 4] = ["role", "name", "parentId", "myRights"];
const ROLE_PROP: [&str; 1] = ["role"];
const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";

struct LocalNode {
    local: LocalId,
    parent: Option<LocalId>,
    name: FoldedName,
    original_name: String,
    role: Option<String>,
    candidate: bool,
}

struct TargetNode {
    id: String,
    parent: Option<String>,
    name: FoldedName,
    role: Option<String>,
    may_delete: bool,
}

struct TargetTree<'t> {
    roots: Vec<&'t TargetNode>,
    children: HashMap<&'t str, Vec<&'t TargetNode>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Existing {
    Compatible,
    Incompatible,
    Unreadable,
}

impl Existing {
    fn refusal(self) -> Option<&'static str> {
        match self {
            Existing::Compatible => None,
            Existing::Incompatible => Some("has another role"),
            Existing::Unreadable => Some("could not be read"),
        }
    }
}

enum ParentTarget {
    Root,
    Created(JmapId),
    Missing(LocalId),
}

impl LocalNode {
    fn depth(&self, parents: &HashMap<LocalId, Option<LocalId>>) -> usize {
        let mut depth = 0;
        let mut cur = parents.get(&self.local).copied().flatten();
        let mut seen = HashSet::new();
        while let Some(p) = cur {
            if !seen.insert(p) {
                break;
            }
            depth += 1;
            cur = parents.get(&p).copied().flatten();
        }
        depth
    }

    fn is_below(
        &self,
        tops: &HashSet<LocalId>,
        parents: &HashMap<LocalId, Option<LocalId>>,
    ) -> bool {
        if tops.is_empty() {
            return false;
        }
        let mut seen = HashSet::new();
        let mut cur = Some(self.local);
        while let Some(local) = cur {
            if tops.contains(&local) {
                return true;
            }
            if !seen.insert(local) {
                return false;
            }
            cur = parents.get(&local).copied().flatten();
        }
        false
    }

    fn parent_target(&self, ty: ObjectType, maps: &Maps) -> ParentTarget {
        match self.parent {
            None => ParentTarget::Root,
            Some(p) => maps
                .target(ty, p)
                .map_or(ParentTarget::Missing(p), ParentTarget::Created),
        }
    }
}

impl ParentTarget {
    fn id(&self) -> Option<&str> {
        match self {
            ParentTarget::Created(id) => Some(&id.0),
            ParentTarget::Root | ParentTarget::Missing(_) => None,
        }
    }
}

impl<'t> TargetTree<'t> {
    fn new(targets: &'t [TargetNode]) -> TargetTree<'t> {
        let mut tree = TargetTree {
            roots: Vec::new(),
            children: HashMap::new(),
        };
        for t in targets {
            match t.parent.as_deref() {
                None => tree.roots.push(t),
                Some(p) => tree.children.entry(p).or_default().push(t),
            }
        }
        tree
    }

    fn children(&self, parent: Option<&str>) -> &[&'t TargetNode] {
        match parent {
            None => &self.roots,
            Some(p) => self.children.get(p).map_or(&[], Vec::as_slice),
        }
    }

    fn named(&self, parent: Option<&str>, name: &FoldedName) -> Option<&'t TargetNode> {
        self.children(parent)
            .iter()
            .find(|t| &t.name == name)
            .copied()
    }
}

impl Exporter<'_> {
    pub(super) fn reconcile_tree(
        &self,
        ty: ObjectType,
        maps: &mut Maps,
        counts: &mut TypeCounts,
    ) -> Result<Plan, Error> {
        let archive = self.tree_locals(ty)?;
        let locals: Vec<&LocalNode> = archive.iter().collect();
        if ty == ObjectType::FileNode
            && self.export_mode.is_create_only()
            && !locals.iter().any(|n| n.candidate)
        {
            counts.skipped += locals.len() as u64;
            return Ok(Plan::default());
        }
        let targets = self.tree_targets(ty)?;
        let mut matcher = Matcher::new(ty, &targets, &archive);
        let mut failures = Failures::default();

        let mut matched: HashMap<LocalId, &str> = HashMap::new();
        let mut tmatched: HashSet<String> = HashSet::new();

        if ty == ObjectType::Mailbox {
            for t in &targets {
                if let Some(r) = &t.role
                    && let Some(l) = locals.iter().find(|l| {
                        l.role.as_deref() == Some(r.as_str()) && !matched.contains_key(&l.local)
                    })
                {
                    matched.insert(l.local, &t.id);
                    tmatched.insert(t.id.clone());
                }
            }
        }

        let mut local_children: HashMap<Option<LocalId>, Vec<&LocalNode>> = HashMap::new();
        for &n in &locals {
            local_children.entry(n.parent).or_default().push(n);
        }
        let mut blocked: HashSet<LocalId> = HashSet::new();
        let mut stack: Vec<(Option<LocalId>, Option<&str>)> = Vec::with_capacity(matched.len() + 1);
        stack.push((None, None));
        stack.extend(matched.iter().map(|(l, t)| (Some(*l), Some(*t))));
        while let Some((lp, tp)) = stack.pop() {
            for ln in local_children.get(&lp).into_iter().flatten() {
                if matched.contains_key(&ln.local) {
                    continue;
                }
                let tn = match matcher.matching(ln, tp, &tmatched) {
                    Match::Listed { target, renamed } => {
                        if let Some(renamed) = &renamed {
                            self.note_renamed(ln, renamed);
                        }
                        if tmatched.contains(&target.id) {
                            self.record_merge(
                                ty,
                                ln.local,
                                target.id.clone(),
                                "name already present on target",
                                maps,
                                &mut tmatched,
                            );
                        } else {
                            tmatched.insert(target.id.clone());
                        }
                        target
                    }
                    Match::RoleFolder(target) => {
                        self.record_merge(
                            ty,
                            ln.local,
                            target.id.clone(),
                            "the special folder of that name takes its new mail, as no folder is created again after the switch",
                            maps,
                            &mut tmatched,
                        );
                        target
                    }
                    Match::Blocked { derived } => {
                        self.warn_blocked(ln, &archive, &derived);
                        blocked.insert(ln.local);
                        continue;
                    }
                    Match::Unmatched => continue,
                };
                matched.insert(ln.local, &tn.id);
                stack.push((Some(ln.local), Some(&tn.id)));
            }
        }

        for (l, tid) in &matched {
            maps.insert(ty, *l, JmapId((*tid).to_owned()));
        }
        counts.skipped += matched.len() as u64;

        let parents: HashMap<LocalId, Option<LocalId>> =
            locals.iter().map(|n| (n.local, n.parent)).collect();
        let mut to_create: Vec<(usize, &LocalNode)> = Vec::new();
        for &n in locals.iter().filter(|n| !matched.contains_key(&n.local)) {
            if n.candidate {
                to_create.push((n.depth(&parents), n));
            } else {
                if !n.is_below(&blocked, &parents) {
                    maps.mark_absent(ty, n.local);
                }
                counts.skipped += 1;
            }
        }
        to_create.sort_by_key(|(depth, n)| (*depth, ty == ObjectType::Mailbox && n.role.is_none()));

        let mut uploader = Uploader::new(self);
        let mut adopted: HashSet<LocalId> = HashSet::new();
        let mut taken_roles: HashSet<&str> =
            targets.iter().filter_map(|t| t.role.as_deref()).collect();
        for level in to_create.chunk_by(|a, b| a.0 == b.0) {
            let mut batch: Vec<(ClientId, Value)> = Vec::new();
            let mut followers: Vec<(&LocalNode, LocalId, Option<String>)> = Vec::new();
            for &(_, n) in level {
                let parent = match n.parent_target(ty, maps) {
                    ParentTarget::Missing(p) if maps.is_absent(ty, p) => {
                        let absent = ItemError::Absent(ty, p);
                        self.warn_tree_skip(ty, n.local, &absent, counts, &mut failures);
                        maps.mark_absent(ty, n.local);
                        continue;
                    }
                    ParentTarget::Missing(p) => {
                        self.options.logger.warn(format_args!(
                            "{} local {} skipped: parent {p} not created",
                            ty.noun(),
                            n.local
                        ));
                        failures.fail(counts, n.local, format_args!("parent {p} not created"));
                        continue;
                    }
                    parent => parent,
                };
                let place = matcher.place(n, parent.id(), &tmatched);
                if let Some(found) = place.found {
                    match found {
                        Found::Listed(t) => {
                            if let Some(renamed) = &place.renamed {
                                self.note_renamed(n, renamed);
                            }
                            self.record_merge(
                                ty,
                                n.local,
                                t.id.clone(),
                                "name already present on target",
                                maps,
                                &mut tmatched,
                            );
                            counts.skipped += 1;
                        }
                        Found::Sent(first) => followers.push((n, first, place.renamed)),
                    }
                    continue;
                }
                if ty == ObjectType::FileNode {
                    let cid = ClientId::object(n.local);
                    uploader.clear_touched();
                    let obj = match self.tree_create(ty, n.local, maps, &mut uploader) {
                        Ok(o) => o,
                        Err(ItemError::Failed(Error::Cancelled)) => return Err(Error::Cancelled),
                        Err(e) => {
                            self.warn_tree_skip(ty, n.local, &e, counts, &mut failures);
                            continue;
                        }
                    };
                    let outcome = self.create(ty, vec![(cid.clone(), obj)])?;
                    match self.retry_if_blob_missing(ty, &cid, &mut uploader, outcome, |up| {
                        self.tree_create(ty, n.local, maps, up)
                    }) {
                        Ok(outcome) => adopted.extend(self.absorb_tree_outcome(
                            &matcher,
                            &outcome,
                            maps,
                            &mut tmatched,
                            counts,
                            &mut failures,
                        )?),
                        Err(ItemError::Failed(Error::Cancelled)) => return Err(Error::Cancelled),
                        Err(e) => self.warn_tree_skip(ty, n.local, &e, counts, &mut failures),
                    }
                    continue;
                }
                match self.tree_create(ty, n.local, maps, &mut uploader) {
                    Ok(mut obj) => {
                        let renamed = place.renamed.as_deref();
                        if let Some(renamed) = renamed {
                            if let Value::Object(m) = &mut obj {
                                m.insert("name".to_owned(), Value::from(renamed));
                            }
                            let exported = if self.is_dry_run() {
                                "would be exported"
                            } else {
                                "is exported"
                            };
                            self.options.logger.warn(format_args!(
                                "mailbox local {}: \"{}\" {exported} as \"{renamed}\", so that it is not merged into the special folder of that name on the target",
                                n.local, n.original_name
                            ));
                        }
                        let mut sent_role = None;
                        if let Some(r) = n.role.as_deref() {
                            if taken_roles.contains(r) {
                                if let Value::Object(m) = &mut obj {
                                    m.remove("role");
                                }
                                self.options.logger.warn(format_args!(
                                    "mailbox local {}: role \"{r}\" already on the target, creating a plain folder",
                                    n.local
                                ));
                            } else {
                                taken_roles.insert(r);
                                sent_role = Some(r);
                            }
                        }
                        if ty == ObjectType::Mailbox {
                            matcher.record_sent(
                                renamed.map_or_else(|| n.name.clone(), FoldedName::new),
                                Sent {
                                    local: n.local,
                                    parent: parent.id().map(|id| JmapId(id.to_owned())),
                                    role: sent_role,
                                },
                            );
                        }
                        batch.push((ClientId::object(n.local), obj));
                    }
                    Err(ItemError::Failed(Error::Cancelled)) => return Err(Error::Cancelled),
                    Err(e) => self.warn_tree_skip(ty, n.local, &e, counts, &mut failures),
                }
            }
            if !batch.is_empty() {
                let outcome = self.create(ty, batch)?;
                adopted.extend(self.absorb_tree_outcome(
                    &matcher,
                    &outcome,
                    maps,
                    &mut tmatched,
                    counts,
                    &mut failures,
                )?);
            }
            for (node, first, renamed) in followers {
                let local = node.local;
                match maps.target(ty, first) {
                    Some(target) => {
                        if adopted.contains(&first) {
                            let existing = self.existing_target(&matcher, local, &target.0)?;
                            if let Some(reason) = existing.refusal() {
                                self.not_merged(
                                    ty,
                                    local,
                                    &target.0,
                                    reason,
                                    counts,
                                    &mut failures,
                                );
                                continue;
                            }
                        }
                        if self.is_dry_run() {
                            if let Some(collector) = self.collector {
                                collector.unmatched(ty, local);
                            }
                        } else if let Some(renamed) = &renamed {
                            self.note_renamed(node, renamed);
                        }
                        self.record_merge(
                            ty,
                            local,
                            target.0,
                            "name already sent to the target",
                            maps,
                            &mut tmatched,
                        );
                        counts.skipped += 1;
                    }
                    None => {
                        self.options.logger.warn(format_args!(
                            "{} local {local} skipped: local {first} of the same name not created",
                            ty.noun()
                        ));
                        failures.fail(
                            counts,
                            local,
                            format_args!("local {first} of the same name not created"),
                        );
                    }
                }
            }
        }
        if let Some(top) = locals.iter().map(|n| n.local).max() {
            self.settle(ty, top, &failures)?;
        }

        let objs: Vec<TargetObj<'_>> = targets
            .iter()
            .map(|t| TargetObj {
                id: &t.id,
                matched: tmatched.contains(&t.id),
                protected: t.role.is_some(),
                may_delete: t.may_delete,
                parent: t.parent.as_deref(),
            })
            .collect();
        Ok(Plan::prune(TargetObj::candidates(
            &objs,
            DestroyOrder::LeafFirst,
        )))
    }

    fn tree_locals(&self, ty: ObjectType) -> Result<Vec<LocalNode>, Error> {
        let candidates = self.candidates(ty)?;
        let table = ty.table();
        let mut stmt = self
            .store
            .connection()
            .prepare(&format!(
                "SELECT id, parent_id, name, role, {CANDIDATE} FROM {table}"
            ))
            .map_err(Error::partial)?;
        stmt.query_map(self.candidate_params(ty, candidates), |r| {
            let original_name: String = r.get(2)?;
            Ok(LocalNode {
                local: r.get(0)?,
                parent: r.get(1)?,
                name: FoldedName::new(&original_name),
                original_name,
                role: r.get(3)?,
                candidate: r.get(4)?,
            })
        })
        .and_then(Iterator::collect)
        .map_err(Error::partial)
    }

    fn tree_targets(&self, ty: ObjectType) -> Result<Vec<TargetNode>, Error> {
        let list = self.query_get(ty, Some(&TARGET_PROPS))?;
        let mut own_rights: HashMap<&str, bool> = HashMap::with_capacity(list.len());
        for v in &list {
            let v = TargetJson(v);
            if let (Some(id), Some(may)) = (v.id(), v.may_delete()) {
                own_rights.insert(id, may);
            }
        }
        Ok(list
            .iter()
            .filter_map(|v| {
                let v = TargetJson(v);
                let id = v.id()?;
                let parent = v.text("parentId");
                let may_delete = own_rights
                    .get(id)
                    .or_else(|| parent.and_then(|p| own_rights.get(p)))
                    .copied()
                    .unwrap_or(true);
                Some(TargetNode {
                    id: id.to_owned(),
                    parent: parent.map(str::to_owned),
                    name: FoldedName::new(v.text("name")?),
                    role: v.text("role").map(str::to_owned),
                    may_delete,
                })
            })
            .collect())
    }

    fn record_merge(
        &self,
        ty: ObjectType,
        local: LocalId,
        target_id: String,
        reason: &str,
        maps: &mut Maps,
        tmatched: &mut HashSet<String>,
    ) {
        self.options.logger.warn(format_args!(
            "{} local {local} merged into existing target {target_id}: {reason}",
            ty.noun()
        ));
        maps.insert(ty, local, JmapId(target_id.clone()));
        tmatched.insert(target_id);
    }

    fn absorb_tree_outcome(
        &self,
        matcher: &Matcher<'_>,
        outcome: &SetOutcome,
        maps: &mut Maps,
        tmatched: &mut HashSet<String>,
        counts: &mut TypeCounts,
        failures: &mut Failures,
    ) -> Result<Vec<LocalId>, Error> {
        let ty = matcher.ty;
        maps.record_created(ty, outcome, counts);
        let mut adopted = Vec::new();
        for (cid, err) in &outcome.not_created {
            let (Some(local), Some(existing)) =
                (ClientId::parse(cid), TargetJson(err).existing_id())
            else {
                self.warn_not_created(ty, cid, err, counts, failures);
                continue;
            };
            match self.existing_target(matcher, local, existing)?.refusal() {
                Some(reason) => self.not_merged(ty, local, existing, reason, counts, failures),
                None => {
                    self.record_merge(
                        ty,
                        local,
                        existing.to_owned(),
                        "alreadyExists: reusing existing target",
                        maps,
                        tmatched,
                    );
                    counts.skipped += 1;
                    adopted.push(local);
                }
            }
        }
        Ok(adopted)
    }

    fn not_merged(
        &self,
        ty: ObjectType,
        local: LocalId,
        existing: &str,
        reason: &str,
        counts: &mut TypeCounts,
        failures: &mut Failures,
    ) {
        self.options.logger.warn(format_args!(
            "{} local {local} not merged: the existing target {existing} {reason}; it is retried",
            ty.noun()
        ));
        failures.fail(
            counts,
            local,
            format_args!("alreadyExists: the existing target {existing} {reason}"),
        );
    }

    fn existing_target(
        &self,
        matcher: &Matcher<'_>,
        local: LocalId,
        existing: &str,
    ) -> Result<Existing, Error> {
        let ty = matcher.ty;
        if ty != ObjectType::Mailbox {
            return Ok(Existing::Compatible);
        }
        let Some(node) = matcher.archive.iter().find(|n| n.local == local) else {
            return Ok(Existing::Unreadable);
        };
        let fetched;
        let role = if let Some(t) = matcher.targets.iter().find(|t| t.id == existing) {
            t.role.as_deref()
        } else {
            let ids = [JmapId(existing.to_owned())];
            fetched = match self
                .account
                .get::<Value>(ty.jmap_name(), &ids, Some(&ROLE_PROP))
            {
                Ok(got) => got.list,
                Err(e) => {
                    let e = Error::from(e);
                    if e.aborts_run() {
                        return Err(e);
                    }
                    self.options.logger.warn(format_args!(
                        "reading target {} {existing} failed: {e}",
                        ty.noun()
                    ));
                    return Ok(Existing::Unreadable);
                }
            };
            match fetched
                .iter()
                .find(|v| TargetJson(v).id() == Some(existing))
            {
                Some(found) => TargetJson(found).text("role"),
                None => return Ok(Existing::Unreadable),
            }
        };
        Ok(if matcher.compatible(node, role) {
            Existing::Compatible
        } else {
            Existing::Incompatible
        })
    }

    fn warn_blocked(&self, local: &LocalNode, archive: &[LocalNode], derived: &str) {
        let nodes: HashMap<LocalId, Node<'_, LocalId>> = archive
            .iter()
            .map(|n| {
                let node = Node {
                    name: n.original_name.as_str(),
                    parent: n.parent,
                };
                (n.local, node)
            })
            .collect();
        let path = path_of(&nodes, local.local).unwrap_or_else(|| local.original_name.clone());
        self.options.logger.warn(format_args!(
            "mailbox local {} not mapped: \"{path}\" on the target is a special folder and \"{derived}\" does not exist; new mail of this folder fails and is retried; rename the folder that holds its earlier mail to \"{derived}\", or create it with its subfolders, then export again",
            local.local
        ));
    }

    fn note_renamed(&self, local: &LocalNode, renamed: &str) {
        self.options.logger.note(format_args!(
            "mailbox local {}: \"{}\" is on the target as \"{renamed}\"",
            local.local, local.original_name
        ));
    }

    fn warn_tree_skip(
        &self,
        ty: ObjectType,
        local: LocalId,
        e: &ItemError,
        counts: &mut TypeCounts,
        failures: &mut Failures,
    ) {
        self.options
            .logger
            .warn(format_args!("{} local {local} skipped: {e}", ty.noun()));
        failures.item(counts, local, e);
    }

    fn tree_create(
        &self,
        ty: ObjectType,
        local: LocalId,
        maps: &Maps,
        uploader: &mut Uploader<'_>,
    ) -> Result<Value, ItemError> {
        let conn = self.store.connection();
        let resolve = |ty, id| maps.target(ty, id);
        if ty == ObjectType::Mailbox {
            let wire = conn
                .query_row(
                    &format!("{} WHERE id = ?1", Mailbox::SELECT),
                    params![local],
                    |row| Ok(Mailbox::from_row(row, &resolve)),
                )
                .map_err(Error::partial)??;
            return Ok(serde_json::to_value(&wire).map_err(Error::partial)?);
        }
        let row = conn
            .query_row(
                &format!("{} WHERE id = ?1", FileNodeRow::SELECT),
                params![local],
                |row| Ok(FileNodeRow::from_row(row, &resolve)),
            )
            .map_err(Error::partial)??;
        let mut wire = row.wire;
        if let NodeKind::File(file) = &mut wire.kind {
            file.media_type = file.media_type.take().and_then(MediaType::into_essence);
            if let Some(blob) = row.blob {
                let media_type = file.media_type.as_deref().unwrap_or(DEFAULT_MEDIA_TYPE);
                file.blob_id = Some(uploader.upload(blob, media_type)?);
            }
        }
        let mut obj = serde_json::to_value(&wire).map_err(Error::partial)?;
        if let Value::Object(m) = &mut obj {
            m.remove("created");
            m.remove("modified");
            m.remove("isSubscribed");
        }
        Ok(obj)
    }
}
