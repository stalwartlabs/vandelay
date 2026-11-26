/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use super::super::sieve_map::migrated_name;
use super::{LocalNode, TargetNode, TargetTree};
use crate::archive::LocalId;
use crate::jmap::wire::JmapId;
use crate::sync::keys::FoldedName;
use crate::types::ObjectType;

const INBOX_ROLE: &str = "inbox";

pub(super) struct Sent<'t> {
    pub(super) local: LocalId,
    pub(super) parent: Option<JmapId>,
    pub(super) role: Option<&'t str>,
}

pub(super) struct Matcher<'t> {
    pub(super) ty: ObjectType,
    tree: TargetTree<'t>,
    pub(super) targets: &'t [TargetNode],
    pub(super) archive: &'t [LocalNode],
    holders: HashMap<&'t str, &'t LocalNode>,
    sent: HashMap<FoldedName, Vec<Sent<'t>>>,
}

#[derive(Clone, Copy)]
pub(super) enum Found<'t> {
    Listed(&'t TargetNode),
    Sent(LocalId),
}

enum Slot<'t> {
    Free,
    Taken,
    Found(Found<'t>),
}

pub(super) struct Place<'t> {
    pub(super) renamed: Option<String>,
    pub(super) found: Option<Found<'t>>,
}

pub(super) enum Match<'t> {
    Listed {
        target: &'t TargetNode,
        renamed: Option<String>,
    },
    RoleFolder(&'t TargetNode),
    Blocked {
        derived: String,
    },
    Unmatched,
}

impl<'t> Place<'t> {
    fn listed(self) -> Match<'t> {
        match self.found {
            Some(Found::Listed(target)) => Match::Listed {
                target,
                renamed: self.renamed,
            },
            Some(Found::Sent(_)) | None => Match::Unmatched,
        }
    }
}

fn expires(role: &str) -> bool {
    hashify::set!(role.as_bytes(), "trash", "junk")
}

impl<'t> Matcher<'t> {
    pub(super) fn new(
        ty: ObjectType,
        targets: &'t [TargetNode],
        archive: &'t [LocalNode],
    ) -> Matcher<'t> {
        let mut holders = HashMap::new();
        if ty == ObjectType::Mailbox {
            for node in archive {
                if let Some(role) = node.role.as_deref() {
                    holders.entry(role).or_insert(node);
                }
            }
        }
        Matcher {
            ty,
            tree: TargetTree::new(targets),
            targets,
            archive,
            holders,
            sent: HashMap::new(),
        }
    }

    pub(super) fn record_sent(&mut self, name: FoldedName, sent: Sent<'t>) {
        self.sent.entry(name).or_default().push(sent);
    }

    pub(super) fn compatible(&self, local: &LocalNode, role: Option<&str>) -> bool {
        let Some(role) = role else {
            return true;
        };
        match local.role.as_deref() {
            Some(own) => own == role,
            None if role == INBOX_ROLE => true,
            None if expires(role) => false,
            None => self
                .holders
                .get(role)
                .is_some_and(|holder| holder.parent == local.parent && holder.name == local.name),
        }
    }

    pub(super) fn matching(
        &self,
        local: &LocalNode,
        parent: Option<&str>,
        tmatched: &HashSet<String>,
    ) -> Match<'t> {
        if self.ty != ObjectType::Mailbox {
            return self
                .tree
                .children(parent)
                .iter()
                .find(|t| !tmatched.contains(&t.id) && t.name == local.name)
                .map_or(Match::Unmatched, |&target| Match::Listed {
                    target,
                    renamed: None,
                });
        }
        if local.candidate {
            return self.place(local, parent, tmatched).listed();
        }
        let held = match self.slot(local, parent, &local.name, tmatched) {
            Slot::Found(found) => {
                let place = Place {
                    renamed: None,
                    found: Some(found),
                };
                return place.listed();
            }
            Slot::Taken => true,
            Slot::Free => false,
        };
        let (derived, found) = self.derive(local, parent, tmatched);
        if let Some(Found::Listed(target)) = found {
            return Match::Listed {
                target,
                renamed: Some(derived),
            };
        }
        if !held {
            return Match::Unmatched;
        }
        if local.role.is_none()
            && let Some(target) = self.lasting_role_folder(local, parent, tmatched)
        {
            return Match::RoleFolder(target);
        }
        Match::Blocked { derived }
    }

    fn lasting_role_folder(
        &self,
        local: &LocalNode,
        parent: Option<&str>,
        tmatched: &HashSet<String>,
    ) -> Option<&'t TargetNode> {
        let mut first = None;
        for &t in self.tree.children(parent) {
            if t.name != local.name || !t.role.as_deref().is_some_and(|role| !expires(role)) {
                continue;
            }
            if !tmatched.contains(&t.id) {
                return Some(t);
            }
            first.get_or_insert(t);
        }
        first
    }

    pub(super) fn place(
        &self,
        local: &LocalNode,
        parent: Option<&str>,
        tmatched: &HashSet<String>,
    ) -> Place<'t> {
        if self.ty != ObjectType::Mailbox {
            return Place {
                renamed: None,
                found: self.tree.named(parent, &local.name).map(Found::Listed),
            };
        }
        let found = match self.slot(local, parent, &local.name, tmatched) {
            Slot::Found(found) => Some(found),
            Slot::Free => None,
            Slot::Taken => {
                let (renamed, found) = self.derive(local, parent, tmatched);
                return Place {
                    renamed: Some(renamed),
                    found,
                };
            }
        };
        Place {
            renamed: None,
            found,
        }
    }

    fn derive(
        &self,
        local: &LocalNode,
        parent: Option<&str>,
        tmatched: &HashSet<String>,
    ) -> (String, Option<Found<'t>>) {
        let mut found = None;
        let renamed = migrated_name(local.original_name.trim(), |candidate| {
            let name = FoldedName::new(candidate);
            if self
                .archive
                .iter()
                .any(|n| n.parent == local.parent && n.name == name)
            {
                return true;
            }
            match self.slot(local, parent, &name, tmatched) {
                Slot::Taken => true,
                Slot::Free => false,
                Slot::Found(existing) => {
                    found = Some(existing);
                    false
                }
            }
        });
        (renamed, found)
    }

    fn slot(
        &self,
        local: &LocalNode,
        parent: Option<&str>,
        name: &FoldedName,
        tmatched: &HashSet<String>,
    ) -> Slot<'t> {
        let mut merge = None;
        let mut taken = false;
        for &t in self.tree.children(parent) {
            if t.name != *name {
                continue;
            }
            if !self.compatible(local, t.role.as_deref()) {
                taken = true;
            } else if tmatched.contains(&t.id) {
                merge.get_or_insert(t);
            } else {
                return Slot::Found(Found::Listed(t));
            }
        }
        if let Some(t) = merge {
            return Slot::Found(Found::Listed(t));
        }
        for sent in self.sent.get(name).into_iter().flatten() {
            if sent.parent.as_ref().map(|p| p.0.as_str()) != parent {
                continue;
            }
            if self.compatible(local, sent.role) {
                return Slot::Found(Found::Sent(sent.local));
            }
            taken = true;
        }
        if taken { Slot::Taken } else { Slot::Free }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/export/tree/matcher/tests.rs"]
mod tests;
