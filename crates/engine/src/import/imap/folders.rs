/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{BTreeMap, HashMap, HashSet};

use regex::Regex;

use crate::archive::rows::MailboxFacts;
use crate::imap::automap::{Automap, FolderRole, SpecialUse};
use crate::imap::name::NameEncoding;
use crate::imap::response::{NamespaceEntry, Untagged};
use crate::import::Selection;
use crate::sync::tree::FolderPath;

pub(super) const INBOX: &str = "INBOX";

#[derive(Debug, Clone, Default)]
pub struct FolderStatus {
    pub uidvalidity: Option<u64>,
    pub uidnext: Option<u64>,
    pub messages: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredFolder {
    pub name: String,
    pub wire_name: String,
    pub delimiter: Option<char>,
    pub attributes: Vec<String>,
    pub subscribed: bool,
    pub selectable: bool,
    pub status: Option<FolderStatus>,
}

#[derive(Debug, Clone)]
pub struct ResolvedFolder {
    pub name: String,
    pub wire_name: String,
    pub leaf: String,
    pub parent_path: Option<String>,
    pub delimiter: Option<char>,
    pub role: Option<FolderRole>,
    pub subscribed: bool,
    pub selectable: bool,
    pub status: Option<FolderStatus>,
}

impl ResolvedFolder {
    pub fn role_name(&self) -> Option<&'static str> {
        self.role.map(FolderRole::role)
    }
}

#[derive(Debug)]
pub struct Resolution {
    pub folders: Vec<ResolvedFolder>,
    pub ambiguous: Vec<&'static str>,
    pub claimed: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderScope {
    All,
    Subscribed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespaces {
    All,
    Personal,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamespacePrefixes {
    personal: Vec<NamespaceEntry>,
    foreign: Vec<NamespaceEntry>,
}

impl NamespacePrefixes {
    pub fn from_untagged(untagged: Vec<Untagged>) -> Option<NamespacePrefixes> {
        untagged.into_iter().find_map(|u| match u {
            Untagged::Namespace {
                personal,
                mut others,
                shared,
            } => {
                others.extend(shared);
                Some(NamespacePrefixes {
                    personal,
                    foreign: others,
                })
            }
            _ => None,
        })
    }

    pub fn personal_prefix(&self) -> &str {
        self.personal.first().map_or("", |e| e.prefix.as_str())
    }

    fn longest(entries: &[NamespaceEntry], wire_name: &str) -> Option<usize> {
        entries
            .iter()
            .filter(|e| {
                strip_namespace(&e.prefix, wire_name).is_some()
                    || e.delimiter
                        .and_then(|d| e.prefix.strip_suffix(d))
                        .is_some_and(|root| strip_namespace(root, wire_name) == Some(""))
            })
            .map(|e| e.prefix.len())
            .max()
    }
}

fn strip_namespace<'a>(prefix: &str, wire_name: &'a str) -> Option<&'a str> {
    if let (Some((prefix_head, prefix_tail)), Some((name_head, name_tail))) = (
        prefix.split_at_checked(INBOX.len()),
        wire_name.split_at_checked(INBOX.len()),
    ) && prefix_head.eq_ignore_ascii_case(INBOX)
        && name_head.eq_ignore_ascii_case(INBOX)
        && !prefix_tail.starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        return name_tail.strip_prefix(prefix_tail);
    }
    wire_name.strip_prefix(prefix)
}

impl Namespaces {
    pub fn keeps(self, wire_name: &str, prefixes: &NamespacePrefixes) -> bool {
        match self {
            Namespaces::All => true,
            Namespaces::Personal => {
                wire_name.eq_ignore_ascii_case(INBOX)
                    || match NamespacePrefixes::longest(&prefixes.foreign, wire_name) {
                        None => true,
                        Some(foreign) => NamespacePrefixes::longest(&prefixes.personal, wire_name)
                            .is_some_and(|personal| personal >= foreign),
                    }
            }
        }
    }
}

pub struct FolderFilters {
    pub include: Vec<Regex>,
    pub exclude: Vec<Regex>,
    pub exclude_special: Vec<String>,
    pub explicit: Vec<String>,
    pub scope: FolderScope,
    pub automap: Automap,
    pub namespaces: Namespaces,
    pub prefixes: NamespacePrefixes,
}

impl DiscoveredFolder {
    fn courier_prefix(folders: &[DiscoveredFolder]) -> Option<String> {
        let mut delimiter = None;
        for folder in folders
            .iter()
            .filter(|f| f.selectable && !f.name.eq_ignore_ascii_case(INBOX))
        {
            let d = folder.delimiter?;
            if delimiter.is_some_and(|seen| seen != d) {
                return None;
            }
            let (head, tail) = folder.name.split_at_checked(INBOX.len())?;
            if !head.eq_ignore_ascii_case(INBOX) || !tail.starts_with(d) {
                return None;
            }
            delimiter = Some(d);
        }
        delimiter.map(|d| {
            let mut prefix = String::with_capacity(INBOX.len() + d.len_utf8());
            prefix.push_str(INBOX);
            prefix.push(d);
            prefix
        })
    }

    pub fn collect(
        untagged: &[Untagged],
        encoding: NameEncoding,
    ) -> Result<Vec<DiscoveredFolder>, String> {
        let mut subscribed = HashSet::new();
        let mut statuses: HashMap<String, FolderStatus> = HashMap::new();
        let mut found = BTreeMap::new();
        for u in untagged {
            match u {
                Untagged::Lsub { name, .. } => {
                    subscribed.insert(encoding.mailbox(name).map_err(|e| e.to_string())?);
                }
                Untagged::List {
                    attributes,
                    delimiter,
                    name,
                } => {
                    let canonical = encoding.mailbox(name).map_err(|e| e.to_string())?;
                    let selectable = !attributes.iter().any(|a| {
                        hashify::set_ignore_case!(a.as_bytes(), "\\noselect", "\\nonexistent")
                    });
                    if attributes
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case("\\subscribed"))
                    {
                        subscribed.insert(canonical.clone());
                    }
                    found.insert(
                        canonical.clone(),
                        DiscoveredFolder {
                            name: canonical,
                            wire_name: name.clone(),
                            delimiter: *delimiter,
                            attributes: attributes.clone(),
                            subscribed: false,
                            selectable,
                            status: None,
                        },
                    );
                }
                Untagged::Status { mailbox, items } => {
                    let canonical = encoding.mailbox(mailbox).map_err(|e| e.to_string())?;
                    statuses.insert(
                        canonical,
                        FolderStatus {
                            uidvalidity: items.get("UIDVALIDITY").copied(),
                            uidnext: items.get("UIDNEXT").copied(),
                            messages: items.get("MESSAGES").copied(),
                        },
                    );
                }
                _ => {}
            }
        }
        Ok(found
            .into_values()
            .map(|mut f| {
                f.subscribed = subscribed.contains(&f.name);
                f.status = statuses.remove(&f.name);
                f
            })
            .collect())
    }
}

impl ResolvedFolder {
    fn path_parts(name: &str, delimiter: Option<char>) -> (String, Option<String>) {
        match delimiter {
            Some(d) => {
                let path = FolderPath::new(name, d);
                (path.leaf().to_owned(), path.parent().map(str::to_owned))
            }
            None => (name.to_owned(), None),
        }
    }

    fn depth(&self) -> usize {
        match (self.parent_path.as_deref(), self.delimiter) {
            (Some(parent), Some(d)) => FolderPath::new(parent, d).depth() + 1,
            _ => 0,
        }
    }

    pub fn sort_parents_first(resolved: &mut [ResolvedFolder]) {
        resolved.sort_by(|a, b| a.depth().cmp(&b.depth()).then_with(|| a.name.cmp(&b.name)));
    }
}

impl FolderFilters {
    pub(crate) fn selection(&self) -> Selection {
        if self.include.is_empty()
            && self.exclude.is_empty()
            && self.exclude_special.is_empty()
            && self.explicit.is_empty()
            && self.scope == FolderScope::All
        {
            Selection::Whole
        } else {
            Selection::Narrowed
        }
    }

    pub(crate) fn selects_archived(&self, name: &str, facts: Option<&MailboxFacts>) -> bool {
        if !self.matches(name) {
            return false;
        }
        if self.scope == FolderScope::All && self.exclude_special.is_empty() {
            return true;
        }
        let Some(facts) = facts else {
            return false;
        };
        (self.scope == FolderScope::All || facts.subscribed)
            && !facts.role.as_deref().is_some_and(|role| {
                self.exclude_special
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(role))
            })
    }

    pub fn apply(&self, folders: Vec<DiscoveredFolder>) -> Resolution {
        let mut resolved: Vec<ResolvedFolder> = Vec::with_capacity(folders.len());
        let mut others: HashMap<String, DiscoveredFolder> = HashMap::new();
        let claimed: Vec<&'static str> = folders
            .iter()
            .flat_map(|f| SpecialUse::roles(&f.attributes))
            .collect();
        let personal = self.prefixes.personal_prefix();
        let courier = personal
            .is_empty()
            .then(|| DiscoveredFolder::courier_prefix(&folders))
            .flatten();
        let prefix = courier.as_deref().unwrap_or(personal);
        let mut classified: Vec<(DiscoveredFolder, Option<FolderRole>)> = folders
            .into_iter()
            .map(|f| {
                let role = f
                    .selectable
                    .then(|| self.automap.classify(&f.name, &f.attributes, prefix))
                    .flatten();
                (f, role)
            })
            .collect();
        let ambiguous = FolderRole::settle(&mut classified, &claimed, |(_, role)| role);
        for (f, role) in classified {
            if !f.selectable
                || !self.matches(&f.name)
                || (self.scope == FolderScope::Subscribed && !f.subscribed)
                || !self.namespaces.keeps(&f.wire_name, &self.prefixes)
                || role.is_some_and(|r| {
                    self.exclude_special
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case(r.role()))
                })
            {
                others.insert(f.name.clone(), f);
                continue;
            }
            let (leaf, parent_path) = ResolvedFolder::path_parts(&f.name, f.delimiter);
            resolved.push(ResolvedFolder {
                name: f.name,
                wire_name: f.wire_name,
                leaf,
                parent_path,
                delimiter: f.delimiter,
                role,
                subscribed: f.subscribed,
                selectable: true,
                status: f.status,
            });
        }
        let mut present: HashSet<String> = resolved.iter().map(|f| f.name.clone()).collect();
        let mut structural: Vec<ResolvedFolder> = Vec::new();
        for child in &resolved {
            let mut parent = child.parent_path.clone();
            let mut child_wire = child.wire_name.clone();
            let mut delim = child.delimiter;
            while let Some(name) = parent {
                if present.contains(&name) {
                    break;
                }
                let ancestor = match others.remove(&name) {
                    Some(d) => {
                        let delimiter = d.delimiter.or(delim);
                        let (leaf, parent_path) = ResolvedFolder::path_parts(&d.name, delimiter);
                        ResolvedFolder {
                            name: d.name,
                            wire_name: d.wire_name,
                            leaf,
                            parent_path,
                            delimiter,
                            role: None,
                            subscribed: d.subscribed,
                            selectable: false,
                            status: None,
                        }
                    }
                    None => {
                        let wire_name = match delim.and_then(|d| child_wire.rsplit_once(d)) {
                            Some((p, _)) => p.to_owned(),
                            None => name.clone(),
                        };
                        let (leaf, parent_path) = ResolvedFolder::path_parts(&name, delim);
                        ResolvedFolder {
                            name,
                            wire_name,
                            leaf,
                            parent_path,
                            delimiter: delim,
                            role: None,
                            subscribed: false,
                            selectable: false,
                            status: None,
                        }
                    }
                };
                present.insert(ancestor.name.clone());
                parent = ancestor.parent_path.clone();
                child_wire.clone_from(&ancestor.wire_name);
                delim = ancestor.delimiter;
                structural.push(ancestor);
            }
        }
        resolved.extend(structural);
        Resolution {
            folders: resolved,
            ambiguous,
            claimed,
        }
    }

    fn matches(&self, name: &str) -> bool {
        if !self.explicit.is_empty() {
            return self.explicit.iter().any(|e| e == name);
        }
        if !self.include.is_empty() && !self.include.iter().any(|r| r.is_match(name)) {
            return false;
        }
        !self.exclude.iter().any(|r| r.is_match(name))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/imap/folders/tests.rs"]
mod tests;
