/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;

use regex::Regex;

use crate::archive::rows::MailboxFacts;
use crate::imap::automap::Automap;
use crate::import::imap::folders::{FolderFilters, FolderScope, NamespacePrefixes, Namespaces};
use crate::zimbra::ZimbraError;
use crate::zimbra::api::{Folder, FolderAnswer};

const CHATS: &str = "14";
const DOCUMENT_VIEW: &str = "document";
const INBOX_ID: &str = "2";
const INBOX: &str = "INBOX";
const INBOX_ROLE: &str = "inbox";
const SEPARATOR: char = '/';
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub key: Box<str>,
    pub name: Box<str>,
    pub parent: Option<usize>,
    pub role: Option<&'static str>,
    pub listed: bool,
}

#[derive(Debug, Default)]
pub struct Folders {
    mailboxes: Vec<Mailbox>,
    present: HashSet<Box<str>>,
}

#[derive(Clone, Copy)]
enum Wanted<'f> {
    Mail(&'f FolderFilters),
    Documents,
}

struct Node<'a> {
    key: &'a str,
    name: &'a str,
    path: Box<str>,
    parent: Option<usize>,
    role: Option<&'static str>,
    selected: bool,
}

impl Folders {
    pub fn filters(
        include: Vec<Regex>,
        exclude: Vec<Regex>,
        exclude_special: Vec<String>,
    ) -> FolderFilters {
        FolderFilters {
            include,
            exclude,
            exclude_special,
            explicit: Vec::new(),
            scope: FolderScope::All,
            automap: Automap::Enabled,
            namespaces: Namespaces::All,
            prefixes: NamespacePrefixes::default(),
        }
    }

    pub fn all(answer: &FolderAnswer) -> Result<Folders, ZimbraError> {
        Folders::new(
            answer,
            &Folders::filters(Vec::new(), Vec::new(), Vec::new()),
        )
    }

    pub fn holds_inbox(&self) -> bool {
        self.mailboxes
            .iter()
            .any(|mailbox| mailbox.role == Some(INBOX_ROLE))
    }

    pub fn new(answer: &FolderAnswer, filters: &FolderFilters) -> Result<Folders, ZimbraError> {
        Folders::walk(answer, Wanted::Mail(filters))
    }

    pub fn documents(answer: &FolderAnswer) -> Result<Folders, ZimbraError> {
        Folders::walk(answer, Wanted::Documents)
    }

    fn walk(answer: &FolderAnswer, wanted: Wanted<'_>) -> Result<Folders, ZimbraError> {
        let mut nodes: Vec<Node<'_>> = Vec::new();
        let mut present: HashSet<Box<str>> = HashSet::new();
        let mut stack: Vec<(&Folder, Option<usize>, usize)> = answer
            .folders
            .iter()
            .flat_map(|root| root.folders.iter().rev())
            .map(|folder| (folder, None, 1))
            .collect();
        let documents = matches!(wanted, Wanted::Documents);
        while let Some((folder, parent, depth)) = stack.pop() {
            let key = folder.item_id();
            if key == CHATS || (documents && Folders::not_briefcase(key)) {
                continue;
            }
            if depth > MAX_DEPTH {
                return Err(ZimbraError::Malformed(format!(
                    "the folder tree is deeper than {MAX_DEPTH} levels"
                )));
            }
            if !present.insert(key.into()) {
                continue;
            }
            let name = match (parent, key) {
                (None, INBOX_ID) => INBOX,
                _ if folder.name.is_empty() => key,
                _ => &folder.name,
            };
            let path: Box<str> = match parent.and_then(|at| nodes.get(at)) {
                Some(parent) => {
                    let mut path = String::with_capacity(parent.path.len() + 1 + name.len());
                    path.push_str(&parent.path);
                    path.push(SEPARATOR);
                    path.push_str(name);
                    path.into_boxed_str()
                }
                None => name.into(),
            };
            let role = Folders::role(key);
            let view = folder.view.as_deref().unwrap_or_default();
            let selected = match wanted {
                Wanted::Mail(filters) => {
                    (view.is_empty() || Folders::is_mail_view(view))
                        && filters.selects_archived(
                            &path,
                            Some(&MailboxFacts {
                                role: role.map(str::to_owned),
                                subscribed: true,
                            }),
                        )
                }
                Wanted::Documents => view == DOCUMENT_VIEW,
            };
            let at = nodes.len();
            nodes.push(Node {
                key,
                name,
                path,
                parent,
                role,
                selected,
            });
            stack.extend(
                folder
                    .folders
                    .iter()
                    .rev()
                    .map(|child| (child, Some(at), depth + 1)),
            );
        }
        let mut kept = vec![false; nodes.len()];
        for (at, node) in nodes.iter().enumerate() {
            if !node.selected {
                continue;
            }
            let mut next = Some(at);
            while let Some(at) = next {
                match kept.get_mut(at) {
                    Some(flag) if !*flag => *flag = true,
                    _ => break,
                }
                next = nodes.get(at).and_then(|node| node.parent);
            }
        }
        let mut index: Vec<Option<usize>> = vec![None; nodes.len()];
        let mut mailboxes = Vec::with_capacity(kept.iter().filter(|kept| **kept).count());
        for (at, (node, kept)) in nodes.iter().zip(&kept).enumerate() {
            if !*kept {
                continue;
            }
            let parent = node
                .parent
                .and_then(|parent| index.get(parent).copied().flatten());
            if let Some(slot) = index.get_mut(at) {
                *slot = Some(mailboxes.len());
            }
            mailboxes.push(Mailbox {
                key: node.key.into(),
                name: node.name.into(),
                parent,
                role: node.role,
                listed: node.selected,
            });
        }
        Ok(Folders { mailboxes, present })
    }

    pub fn mailboxes(&self) -> &[Mailbox] {
        &self.mailboxes
    }

    pub fn is_present(&self, key: &str) -> bool {
        self.present.contains(key)
    }

    fn not_briefcase(key: &str) -> bool {
        hashify::set!(key.as_bytes(), "3", "20")
    }

    fn is_mail_view(view: &str) -> bool {
        hashify::set!(view.as_bytes(), "message", "conversation")
    }

    fn role(key: &str) -> Option<&'static str> {
        hashify::map!(key.as_bytes(), &'static str,
            "2" => INBOX_ROLE,
            "3" => "trash",
            "4" => "junk",
            "5" => "sent",
            "6" => "drafts",
        )
        .copied()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/zimbra/folders/tests.rs"]
mod tests;
