/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use smallvec::{SmallVec, smallvec};

use crate::archive::rows::MailboxFacts;
use crate::gmail::api::Label;
use crate::import::imap::folders::FolderFilters;
use crate::sync::keywords::{Keywords, SystemKeyword};

const UNREAD: &str = "UNREAD";
const STARRED: &str = "STARRED";
const IMPORTANT: &str = "IMPORTANT";
const CHAT: &str = "CHAT";
const IMPORTANT_KEYWORD: &str = "$important";
const ARCHIVE_KEY: &str = "\\Archive";
const ARCHIVE_NAME: &str = "Archive";
const ARCHIVE_ROLE: &str = "archive";
const ALL_MAIL_FOLDER: &str = "[Gmail]/All Mail";
const MAX_DEPTH: usize = 64;

const INBOX: SystemFolder = SystemFolder {
    id: "INBOX",
    folder: "INBOX",
    name: "INBOX",
    role: "inbox",
};
const DRAFT: SystemFolder = SystemFolder {
    id: "DRAFT",
    folder: "[Gmail]/Drafts",
    name: "Drafts",
    role: "drafts",
};
const SENT: SystemFolder = SystemFolder {
    id: "SENT",
    folder: "[Gmail]/Sent Mail",
    name: "Sent Mail",
    role: "sent",
};
const SPAM: SystemFolder = SystemFolder {
    id: "SPAM",
    folder: "[Gmail]/Spam",
    name: "Spam",
    role: "junk",
};
const TRASH: SystemFolder = SystemFolder {
    id: "TRASH",
    folder: "[Gmail]/Trash",
    name: "Trash",
    role: "trash",
};

struct SystemFolder {
    id: &'static str,
    folder: &'static str,
    name: &'static str,
    role: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub key: Box<str>,
    pub name: Box<str>,
    pub parent: Option<usize>,
    pub role: Option<&'static str>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Placement {
    Mailboxes(SmallVec<[usize; 2]>),
    Archive,
    Excluded,
    Chat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Selected(usize),
    LeftOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveSlot {
    Label(usize),
    Created,
    LeftOut,
}

#[derive(Debug, Clone, Copy)]
enum Meaning {
    Folder(Slot),
    Draft(Slot),
    Trash(Slot),
    Spam(Slot),
    Unread,
    Starred,
    Important,
    Chat,
}

#[derive(Debug)]
struct Listed {
    id: Box<str>,
    meaning: Meaning,
}

#[derive(Debug)]
pub struct Labels {
    listed: Vec<Listed>,
    mailboxes: Vec<Mailbox>,
    archive: ArchiveSlot,
}

impl Mailbox {
    pub fn created_archive() -> Mailbox {
        Mailbox {
            key: ARCHIVE_KEY.into(),
            name: ARCHIVE_NAME.into(),
            parent: None,
            role: Some(ARCHIVE_ROLE),
        }
    }
}

impl Labels {
    pub fn new(found: &[Label], filters: &FolderFilters) -> Labels {
        let mut labels = Labels {
            listed: Vec::with_capacity(found.len()),
            mailboxes: Vec::with_capacity(found.len()),
            archive: if Labels::selects(filters, ALL_MAIL_FOLDER, None) {
                ArchiveSlot::Created
            } else {
                ArchiveSlot::LeftOut
            },
        };
        let inbox = labels.system_folder(&INBOX, filters);
        labels.list(INBOX.id, Meaning::Folder(inbox));
        let draft = labels.system_folder(&DRAFT, filters);
        labels.list(DRAFT.id, Meaning::Draft(draft));
        let sent = labels.system_folder(&SENT, filters);
        labels.list(SENT.id, Meaning::Folder(sent));
        labels.list(UNREAD, Meaning::Unread);
        labels.list(STARRED, Meaning::Starred);
        labels.list(IMPORTANT, Meaning::Important);
        labels.user_folders(found, filters);
        if found.iter().any(|label| &*label.id == CHAT) {
            labels.list(CHAT, Meaning::Chat);
        }
        let spam = labels.system_folder(&SPAM, filters);
        labels.list(SPAM.id, Meaning::Spam(spam));
        let trash = labels.system_folder(&TRASH, filters);
        labels.list(TRASH.id, Meaning::Trash(trash));
        labels
    }

    pub fn listed(&self) -> impl Iterator<Item = &str> {
        self.listed.iter().map(|listed| &*listed.id)
    }

    pub fn mailboxes(&self) -> &[Mailbox] {
        &self.mailboxes
    }

    pub fn uses_created_archive(&self) -> bool {
        self.archive == ArchiveSlot::Created
    }

    pub fn folder_of(key: &str) -> Option<&str> {
        match key.strip_prefix('/') {
            Some(path) => Some(path),
            None => Labels::system_key(key).map(|&(folder, _)| folder),
        }
    }

    pub fn selects_key(filters: &FolderFilters, key: &str) -> bool {
        match key.strip_prefix('/') {
            Some(path) => Labels::selects(filters, path, None),
            None => Labels::system_key(key)
                .is_some_and(|&(folder, role)| Labels::selects(filters, folder, role)),
        }
    }

    fn system_key(key: &str) -> Option<&'static (&'static str, Option<&'static str>)> {
        hashify::map!(key.as_bytes(), (&'static str, Option<&'static str>),
            "INBOX" => (INBOX.folder, Some(INBOX.role)),
            "DRAFT" => (DRAFT.folder, Some(DRAFT.role)),
            "SENT" => (SENT.folder, Some(SENT.role)),
            "SPAM" => (SPAM.folder, Some(SPAM.role)),
            "TRASH" => (TRASH.folder, Some(TRASH.role)),
            "\\Archive" => (ALL_MAIL_FOLDER, None),
        )
    }

    fn selects(filters: &FolderFilters, folder: &str, role: Option<&str>) -> bool {
        let facts = MailboxFacts {
            role: role.map(str::to_owned),
            subscribed: true,
        };
        filters.selects_archived(folder, Some(&facts))
    }

    pub fn classify(&self, labels: &[u32], keywords: &mut Keywords) -> Placement {
        let mut mailboxes: SmallVec<[usize; 2]> = SmallVec::new();
        let (mut trash, mut spam) = (None, None);
        let (mut left_out, mut unread, mut chat) = (false, false, false);
        for listed in labels.iter().filter_map(|&at| self.listed.get(at as usize)) {
            let slot = match listed.meaning {
                Meaning::Folder(slot) => slot,
                Meaning::Draft(slot) => {
                    keywords.push_system(SystemKeyword::Draft);
                    slot
                }
                Meaning::Trash(slot) => {
                    trash = Some(slot);
                    continue;
                }
                Meaning::Spam(slot) => {
                    spam = Some(slot);
                    continue;
                }
                Meaning::Unread => {
                    unread = true;
                    continue;
                }
                Meaning::Starred => {
                    keywords.push_system(SystemKeyword::Flagged);
                    continue;
                }
                Meaning::Important => {
                    keywords.push(IMPORTANT_KEYWORD);
                    continue;
                }
                Meaning::Chat => {
                    chat = true;
                    continue;
                }
            };
            match slot {
                Slot::Selected(at) if !mailboxes.contains(&at) => mailboxes.push(at),
                Slot::Selected(_) => {}
                Slot::LeftOut => left_out = true,
            }
        }
        if !unread {
            keywords.push_system(SystemKeyword::Seen);
        }
        keywords.sort();
        if chat {
            return Placement::Chat;
        }
        if let Some(alone) = trash.or(spam) {
            return match alone {
                Slot::Selected(at) => Placement::Mailboxes(smallvec![at]),
                Slot::LeftOut => Placement::Excluded,
            };
        }
        if !mailboxes.is_empty() {
            mailboxes.sort_unstable();
            return Placement::Mailboxes(mailboxes);
        }
        match self.archive {
            _ if left_out => Placement::Excluded,
            ArchiveSlot::Label(at) => Placement::Mailboxes(smallvec![at]),
            ArchiveSlot::Created => Placement::Archive,
            ArchiveSlot::LeftOut => Placement::Excluded,
        }
    }

    fn list(&mut self, id: &str, meaning: Meaning) {
        self.listed.push(Listed {
            id: id.into(),
            meaning,
        });
    }

    fn system_folder(&mut self, system: &SystemFolder, filters: &FolderFilters) -> Slot {
        if !Labels::selects(filters, system.folder, Some(system.role)) {
            return Slot::LeftOut;
        }
        self.mailboxes.push(Mailbox {
            key: system.id.into(),
            name: system.name.into(),
            parent: None,
            role: Some(system.role),
        });
        Slot::Selected(self.mailboxes.len() - 1)
    }

    fn user_folders(&mut self, found: &[Label], filters: &FolderFilters) {
        let mut seen: HashSet<&str> = HashSet::with_capacity(found.len());
        let mut users: Vec<(&str, &str)> = found
            .iter()
            .filter(|label| {
                label.is_user()
                    && !hashify::set!(
                        label.id.as_bytes(),
                        "INBOX",
                        "DRAFT",
                        "SENT",
                        "UNREAD",
                        "STARRED",
                        "IMPORTANT",
                        "CHAT",
                        "SPAM",
                        "TRASH",
                    )
                    && seen.insert(&label.id)
            })
            .map(|label| {
                let path = if label.name.is_empty() {
                    &*label.id
                } else {
                    &*label.name
                };
                (path, &*label.id)
            })
            .collect();
        users.sort_unstable();
        let mut by_path: HashMap<&str, usize> = HashMap::with_capacity(users.len());
        let mut archive = None;
        for (path, id) in users {
            let slot = if Labels::selects(filters, path, None) {
                let nested =
                    path.split('/').nth(MAX_DEPTH).is_none() && !path.split('/').any(str::is_empty);
                let at = self.user_mailbox(path, nested, &mut by_path);
                if archive.is_none() && path.eq_ignore_ascii_case(ARCHIVE_NAME) {
                    archive = Some(at);
                }
                Slot::Selected(at)
            } else {
                Slot::LeftOut
            };
            self.list(id, Meaning::Folder(slot));
        }
        let Some(at) = archive else {
            return;
        };
        if let Some(mailbox) = self.mailboxes.get_mut(at) {
            mailbox.role = Some(ARCHIVE_ROLE);
        }
        if self.archive == ArchiveSlot::Created {
            self.archive = ArchiveSlot::Label(at);
        }
    }

    fn user_mailbox<'f>(
        &mut self,
        path: &'f str,
        nested: bool,
        by_path: &mut HashMap<&'f str, usize>,
    ) -> usize {
        if let Some(&at) = by_path.get(path) {
            return at;
        }
        let (parent, name) = match path.rsplit_once('/') {
            Some((parent, leaf)) if nested => {
                (Some(self.user_mailbox(parent, nested, by_path)), leaf)
            }
            _ => (None, path),
        };
        let mut key = String::with_capacity(path.len() + 1);
        key.push('/');
        key.push_str(path);
        self.mailboxes.push(Mailbox {
            key: key.into_boxed_str(),
            name: name.into(),
            parent,
            role: None,
        });
        let at = self.mailboxes.len() - 1;
        by_path.insert(path, at);
        at
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/gmail/labels/tests.rs"]
mod tests;
