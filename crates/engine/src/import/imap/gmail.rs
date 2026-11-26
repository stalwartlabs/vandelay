/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use smallvec::{SmallVec, smallvec};

use crate::archive::rows::{MailboxRecord, MailboxRole, Subscribed};
use crate::archive::{LocalId, SourceId, Store};
use crate::error::Error;
use crate::imap::automap::SpecialUse;
use crate::imap::client::Capability;
use crate::imap::command::{Command, UidSet};
use crate::imap::name::NameEncoding;
use crate::sync::keywords::Keywords;

use super::control::Control;
use super::fetch::FetchAttrs;
use super::folders::{DiscoveredFolder, ResolvedFolder};

pub(super) const ARCHIVE_FOLDER: &str = "\\Archive";
pub(super) const FETCH_ITEMS: &[&str] = &[
    "UID",
    "FLAGS",
    "INTERNALDATE",
    "RFC822.SIZE",
    "X-GM-LABELS",
    "BODY.PEEK[]",
];
pub(super) const FLAG_ITEMS: &[&str] = &["UID", "FLAGS", "X-GM-LABELS"];
const LABEL_ITEMS: &[&str] = &["UID", "X-GM-LABELS"];
const ARCHIVE_NAME: &str = "Archive";
const ARCHIVE_ROLE: &str = "archive";
const ALL_ROLE: &str = "all";
const INBOX_NAME: &str = "INBOX";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Enumeration {
    Folders,
    AllMail,
}

impl Enumeration {
    pub(super) fn detect(control: &Control, folders: &[ResolvedFolder]) -> Enumeration {
        let all_mail = folders
            .iter()
            .any(|f| f.selectable && f.role_name() == Some(ALL_ROLE));
        if all_mail && control.client().has(Capability::GmailExt) {
            Enumeration::AllMail
        } else {
            Enumeration::Folders
        }
    }

    pub(super) fn includes(self, folder: &ResolvedFolder) -> bool {
        folder.selectable
            && match self {
                Enumeration::Folders => true,
                Enumeration::AllMail => folder
                    .role_name()
                    .is_some_and(|role| hashify::set!(role.as_bytes(), "all", "junk", "trash")),
            }
    }

    pub(super) fn archives_mailbox(self, folder: &ResolvedFolder) -> bool {
        match self {
            Enumeration::Folders => true,
            Enumeration::AllMail => !folder
                .role_name()
                .is_some_and(|role| hashify::set!(role.as_bytes(), "all", "flagged", "important")),
        }
    }

    pub(super) fn files_by_label(self, folder: &ResolvedFolder) -> bool {
        self == Enumeration::AllMail && folder.role_name() == Some(ALL_ROLE)
    }
}

#[derive(Clone, Copy)]
enum SystemLabel {
    Inbox,
    Sent,
    Draft,
    Starred,
    Important,
}

#[derive(Clone, Copy)]
enum RoleSlot {
    Inbox,
    Sent,
    Drafts,
    Archive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Slot {
    Mapped(LocalId),
    Filtered,
    #[default]
    Unknown,
}

#[derive(Debug, Default)]
pub(super) struct Listing {
    names: HashSet<Box<str>>,
    special: SmallVec<[(Box<str>, &'static str); 8]>,
}

impl Listing {
    pub(super) fn new(folders: &[DiscoveredFolder]) -> Listing {
        let mut listing = Listing {
            names: HashSet::with_capacity(folders.len()),
            special: SmallVec::new(),
        };
        for folder in folders.iter().filter(|f| f.selectable) {
            if let Some(role) = SpecialUse::role(&folder.attributes) {
                listing.special.push((folder.name.as_str().into(), role));
            }
            listing.names.insert(folder.name.as_str().into());
        }
        listing
    }

    fn special_use(&self, name: &str) -> Option<&'static str> {
        self.special
            .iter()
            .find_map(|(n, role)| (n.as_ref() == name).then_some(*role))
    }

    fn has_special_use(&self, role: &str) -> bool {
        self.special.iter().any(|(_, r)| *r == role)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Placement {
    Mailboxes(SmallVec<[LocalId; 2]>),
    Archive,
    Excluded,
}

#[derive(Debug, Default)]
pub(super) struct Labels {
    by_name: HashMap<Box<str>, LocalId>,
    listed: HashSet<Box<str>>,
    inbox: Slot,
    sent: Slot,
    drafts: Slot,
    archive: Cell<Option<LocalId>>,
    created: Cell<u64>,
}

pub(crate) fn archive_folder(
    store: Store<'_>,
    folders: &HashMap<String, LocalId>,
) -> rusqlite::Result<Option<LocalId>> {
    if let Some(id) = store.mailboxes().with_role(ARCHIVE_ROLE)?
        && folders.values().any(|local| *local == id)
    {
        return Ok(Some(id));
    }
    Ok(folders.get(ARCHIVE_FOLDER).copied())
}

impl Labels {
    pub(super) fn new(
        store: Store<'_>,
        source: SourceId,
        folders: &[ResolvedFolder],
        listing: Listing,
    ) -> Result<Labels, Error> {
        let ids = store.imap_ids(source);
        let mut labels = Labels {
            by_name: HashMap::with_capacity(folders.len()),
            ..Labels::default()
        };
        let mut roles: SmallVec<[(&'static str, LocalId); 8]> = SmallVec::new();
        for folder in folders.iter().filter(|f| f.selectable) {
            let Some(id) = ids.folder_id(&folder.name)? else {
                continue;
            };
            if let Some(role) = folder.role_name() {
                if listing.special_use(&folder.name) == Some(role) {
                    labels.assign(role, id);
                } else {
                    roles.push((role, id));
                }
            }
            labels.by_name.insert(folder.name.as_str().into(), id);
        }
        for (role, id) in roles {
            labels.assign(role, id);
        }
        for (slot, listed) in [
            (&mut labels.inbox, listing.names.contains(INBOX_NAME)),
            (&mut labels.sent, listing.has_special_use("sent")),
            (&mut labels.drafts, listing.has_special_use("drafts")),
        ] {
            if *slot == Slot::Unknown && listed {
                *slot = Slot::Filtered;
            }
        }
        if labels.archive.get().is_none() {
            labels.archive.set(ids.folder_id(ARCHIVE_FOLDER)?);
        }
        labels.listed = listing.names;
        Ok(labels)
    }

    fn assign(&mut self, role: &str, id: LocalId) {
        let Some(slot) = hashify::map!(role.as_bytes(), RoleSlot,
            "inbox" => RoleSlot::Inbox,
            "sent" => RoleSlot::Sent,
            "drafts" => RoleSlot::Drafts,
            "archive" => RoleSlot::Archive,
        ) else {
            return;
        };
        let slot = match slot {
            RoleSlot::Inbox => &mut self.inbox,
            RoleSlot::Sent => &mut self.sent,
            RoleSlot::Drafts => &mut self.drafts,
            RoleSlot::Archive => {
                if self.archive.get().is_none() {
                    self.archive.set(Some(id));
                }
                return;
            }
        };
        if *slot == Slot::Unknown {
            *slot = Slot::Mapped(id);
        }
    }

    fn user_label(&self, label: &str) -> Slot {
        let decoded = if label.contains('&') {
            NameEncoding::ModifiedUtf7.mailbox(label).ok()
        } else {
            None
        };
        let mut names = decoded.as_deref().into_iter().chain([label]);
        if let Some(id) = names.clone().find_map(|n| self.by_name.get(n)) {
            Slot::Mapped(*id)
        } else if names.any(|n| self.listed.contains(n)) {
            Slot::Filtered
        } else {
            Slot::Unknown
        }
    }

    pub(super) fn created_mailboxes(&self) -> u64 {
        self.created.get()
    }

    pub(super) fn classify(&self, labels: &[String], keywords: &mut Keywords) -> Placement {
        let mut mailboxes: SmallVec<[LocalId; 2]> = SmallVec::new();
        let mut filtered = false;
        let mut unknown = false;
        for label in labels {
            let mailbox = match label.strip_prefix('\\') {
                Some(system) => match hashify::map_ignore_case!(system.as_bytes(), SystemLabel,
                    "Inbox" => SystemLabel::Inbox,
                    "Sent" => SystemLabel::Sent,
                    "Draft" => SystemLabel::Draft,
                    "Drafts" => SystemLabel::Draft,
                    "Starred" => SystemLabel::Starred,
                    "Important" => SystemLabel::Important,
                ) {
                    Some(SystemLabel::Inbox) => self.inbox,
                    Some(SystemLabel::Sent) => self.sent,
                    Some(SystemLabel::Draft) => self.drafts,
                    Some(SystemLabel::Starred) => {
                        keywords.push("$flagged");
                        continue;
                    }
                    Some(SystemLabel::Important) => {
                        keywords.push("$important");
                        continue;
                    }
                    None => continue,
                },
                None => self.user_label(label),
            };
            match mailbox {
                Slot::Mapped(id) if !mailboxes.contains(&id) => mailboxes.push(id),
                Slot::Mapped(_) => {}
                Slot::Filtered => filtered = true,
                Slot::Unknown => unknown = true,
            }
        }
        if !mailboxes.is_empty() {
            mailboxes.sort_unstable();
            Placement::Mailboxes(mailboxes)
        } else if filtered && !unknown {
            Placement::Excluded
        } else {
            Placement::Archive
        }
    }

    pub(super) fn mailboxes(
        &self,
        store: Store<'_>,
        source: SourceId,
        placement: Placement,
    ) -> Result<Option<SmallVec<[LocalId; 2]>>, Error> {
        match placement {
            Placement::Mailboxes(mailboxes) => Ok(Some(mailboxes)),
            Placement::Archive => Ok(Some(smallvec![self.archive(store, source)?])),
            Placement::Excluded => Ok(None),
        }
    }

    fn archive(&self, store: Store<'_>, source: SourceId) -> Result<LocalId, Error> {
        if let Some(id) = self.archive.get() {
            return Ok(id);
        }
        let id = store.mailboxes().insert(&MailboxRecord {
            name: ARCHIVE_NAME,
            parent: None,
            role: Some(MailboxRole::source(ARCHIVE_ROLE)),
            sort_order: 0,
            subscribed: Subscribed::Yes,
        })?;
        store.imap_ids(source).insert_folder(ARCHIVE_FOLDER, id)?;
        self.archive.set(Some(id));
        self.created.set(self.created.get() + 1);
        Ok(id)
    }

    pub(super) fn wanted(
        &self,
        control: &mut Control,
        uids: Vec<u32>,
        batch: usize,
        skipped: &mut u64,
    ) -> Result<Vec<u32>, Error> {
        let mut excluded: Vec<u32> = Vec::new();
        let mut scratch = Keywords::new();
        for chunk in uids.chunks(batch) {
            let set = UidSet::from_sorted(chunk);
            let resp = control.run_collect(&Command::UidFetch {
                set: &set,
                items: LABEL_ITEMS,
            })?;
            for u in resp.untagged {
                let Some(attrs) = FetchAttrs::from_untagged(u) else {
                    continue;
                };
                if let (Some(uid), Some(labels)) = (attrs.uid, attrs.labels.as_deref())
                    && self.classify(labels, &mut scratch) == Placement::Excluded
                {
                    excluded.push(uid);
                }
            }
        }
        if excluded.is_empty() {
            return Ok(uids);
        }
        excluded.sort_unstable();
        *skipped += excluded.len() as u64;
        Ok(uids
            .into_iter()
            .filter(|uid| excluded.binary_search(uid).is_err())
            .collect())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/imap/gmail/tests.rs"]
mod tests;
