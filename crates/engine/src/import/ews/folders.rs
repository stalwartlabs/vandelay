/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use crate::archive::ids::ews::FolderRow;
use crate::archive::rows::{
    AddressBookRecord, CalendarRecord, MailboxRecord, MailboxRole, Subscribed, Write,
};
use crate::archive::{LocalId, Store};
use crate::error::Error;
use crate::exchange::ews::EwsClient;
use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::parse::{
    FindFolderResponse, FindItemResponse, FolderEntry, ResponseMessage,
};
use crate::exchange::ews::types::{DistinguishedFolderId, FolderClass, MailboxKind};
use crate::exchange::ews::xml::{EwsRequest, FolderRef, FolderShape, Traversal};
use crate::import::{Enumerated, Upserted};
use crate::logging::Counted;
use crate::logging::Logger;
use crate::sync::TypeCounts;
use crate::sync::tree::{DanglingParent, ParentMap};

use super::coordinator::EwsCoordinator;
use super::folder_sync::ItemKind;
use super::items::MAX_FIND_ITEM_OFFSET;

const CLASS_SAMPLE_SIZE: u32 = 10;
const FIND_FOLDER_PAGE_SIZE: u32 = 500;
const AVAILABILITY_ALL: &str = "all";
const GET_FOLDER_RESPONSE: &str = "GetFolderResponseMessage";
const ARCHIVE_ROLE: &str = "archive";

const WELL_KNOWN_ROLES: [(DistinguishedFolderId, &str); 5] = [
    (DistinguishedFolderId::Inbox, "inbox"),
    (DistinguishedFolderId::SentItems, "sent"),
    (DistinguishedFolderId::Drafts, "drafts"),
    (DistinguishedFolderId::DeletedItems, "trash"),
    (DistinguishedFolderId::JunkEmail, "junk"),
];

pub struct FolderPlan {
    pub mail: Vec<ClassifiedFolder>,
    pub calendar: Vec<ClassifiedFolder>,
    pub contacts: Vec<ClassifiedFolder>,
    pub well_known_roles: WellKnownRoles,
    pub root_folder_id: String,
    pub mailbox_kind: MailboxKind,
    pub listing: Enumerated,
    pub find_folder: Enumerated,
}

#[derive(Default)]
pub struct WellKnownRoles {
    found: HashMap<String, &'static str>,
    unanswered: Vec<&'static str>,
}

#[derive(Debug, Clone)]
pub struct ClassifiedFolder {
    pub folder: FolderEntry,
    pub kind: FolderClass,
}

struct Discovery<'a> {
    client: &'a EwsClient,
    url: &'a str,
    mailbox_kind: MailboxKind,
    mailbox: Option<&'a str>,
    logger: &'a Logger,
}

enum FolderRecord<'r> {
    Mailbox(MailboxRecord<'r>),
    Calendar(CalendarRecord<'r>),
    AddressBook(AddressBookRecord<'r>),
}

impl FolderPlan {
    pub fn offers(&self, kind: ItemKind) -> bool {
        !matches!(
            (self.mailbox_kind, kind),
            (MailboxKind::Archive, ItemKind::Event | ItemKind::Contact)
        )
    }

    pub fn discover(
        client: &EwsClient,
        url: &str,
        mailbox_kind: MailboxKind,
        mailbox: Option<&str>,
        logger: &Logger,
    ) -> Result<FolderPlan, EwsError> {
        Discovery {
            client,
            url,
            mailbox_kind,
            mailbox: mailbox.filter(|_| mailbox_kind != MailboxKind::PublicFolders),
            logger,
        }
        .plan()
    }

    fn drop_hidden(mut folders: Vec<FolderEntry>) -> Vec<FolderEntry> {
        if !folders.iter().any(|f| f.is_hidden) {
            return folders;
        }
        let by_id: HashMap<&str, &FolderEntry> = folders
            .iter()
            .map(|f| (f.folder_id.id.as_str(), f))
            .collect();
        let keep: Vec<bool> = folders
            .iter()
            .map(|f| {
                let mut current = Some(f);
                for _ in 0..=by_id.len() {
                    let Some(folder) = current else {
                        return true;
                    };
                    if folder.is_hidden {
                        return false;
                    }
                    current = folder
                        .parent_id
                        .as_deref()
                        .and_then(|p| by_id.get(p).copied());
                }
                true
            })
            .collect();
        let mut keep = keep.into_iter();
        folders.retain(|_| keep.next().unwrap_or(true));
        folders
    }

    fn reparent_under_mail(mail: &mut [ClassifiedFolder], parents: &HashMap<String, String>) {
        let nearest: Vec<Option<String>> = {
            let mail_ids: HashSet<&str> = mail
                .iter()
                .map(|f| f.folder.folder_id.id.as_str())
                .collect();
            mail.iter()
                .map(|folder| {
                    let mut parent = folder.folder.parent_id.as_deref();
                    for _ in 0..=parents.len() {
                        match parent {
                            Some(p) if !mail_ids.contains(p) => match parents.get(p) {
                                Some(grandparent) => parent = Some(grandparent),
                                None => break,
                            },
                            _ => break,
                        }
                    }
                    parent.map(str::to_owned)
                })
                .collect()
        };
        for (folder, parent) in mail.iter_mut().zip(nearest) {
            folder.folder.parent_id = parent;
        }
    }

    fn parents_first(folders: &[ClassifiedFolder]) -> Vec<&ClassifiedFolder> {
        let mut tree = ParentMap::with_capacity(DanglingParent::Ignored, folders.len());
        tree.extend(folders.iter().map(|f| {
            (
                f.folder.folder_id.id.as_str(),
                f.folder.parent_id.as_deref(),
            )
        }));
        let mut ordered: Vec<&ClassifiedFolder> = folders.iter().collect();
        ordered.sort_by_cached_key(|f| tree.depth(&f.folder.folder_id.id.as_str()));
        ordered
    }

    fn parent_of(
        &self,
        folder: &ClassifiedFolder,
        placed: &HashMap<&str, LocalId>,
    ) -> Option<LocalId> {
        let parent = folder.folder.parent_id.as_deref()?;
        if parent == self.root_folder_id || parent.is_empty() {
            return None;
        }
        placed.get(parent).copied()
    }
}

impl Discovery<'_> {
    fn find_folders(&self) -> Result<(Vec<FolderEntry>, Enumerated), EwsError> {
        let parent = FolderRef::distinguished(self.mailbox_kind.distinguished_root(), self.mailbox);
        let mut folders: Vec<FolderEntry> = Vec::new();
        let mut previous_len = 0;
        let mut offset: u32 = 0;
        loop {
            let request = EwsRequest::FindFolder {
                parent,
                traversal: Traversal::Deep,
                offset,
                page_size: FIND_FOLDER_PAGE_SIZE,
            };
            let resp = self.client.call(self.url, &request)?;
            let parsed = FindFolderResponse::parse(&resp.body)?;
            let repeated = previous_len > 0
                && parsed.folders.len() == previous_len
                && parsed
                    .folders
                    .iter()
                    .rev()
                    .zip(folders.iter().rev())
                    .all(|(entry, held)| entry.folder_id.id == held.folder_id.id);
            if repeated {
                return Ok((folders, Enumerated::Partial));
            }
            previous_len = parsed.folders.len();
            let returned = u32::try_from(previous_len).unwrap_or(u32::MAX);
            folders.extend(parsed.folders);
            if !parsed.more {
                return Ok((folders, Enumerated::Complete));
            }
            offset = offset.saturating_add(returned);
            if returned == 0 || offset > MAX_FIND_ITEM_OFFSET {
                return Ok((folders, Enumerated::Partial));
            }
        }
    }

    fn plan(&self) -> Result<FolderPlan, EwsError> {
        let (folders, find_folder) = self.find_folders()?;
        self.logger.progress(format_args!(
            "FindFolder returned {}",
            Counted::new(folders.len() as u64, "folder", "folders")
        ));
        if find_folder == Enumerated::Partial {
            self.logger.warn(format_args!(
                "FindFolder stopped before the last folder (an empty or repeated page, or the offset cap {MAX_FIND_ITEM_OFFSET}); vanished folders are kept until a complete listing"
            ));
        }
        let mut listing = find_folder;
        let well_known_roles = self.well_known_roles()?;
        let folders = FolderPlan::drop_hidden(folders);
        let parents: HashMap<String, String> = folders
            .iter()
            .filter_map(|f| Some((f.folder_id.id.clone(), f.parent_id.clone()?)))
            .collect();
        let mut mail = Vec::new();
        let mut calendar = Vec::new();
        let mut contacts = Vec::new();
        for folder in folders {
            let mut class = FolderClass::from_ipf(&folder.folder_class);
            if class == FolderClass::Mail && FolderClass::is_mail_fallback(&folder.folder_class) {
                let classless = folder.folder_class.trim().is_empty();
                if classless && self.mailbox_kind != MailboxKind::Archive {
                    class = match self.sample_kind(&folder) {
                        Ok(sampled) => sampled,
                        Err(e @ EwsError::Cancelled(_)) => return Err(e),
                        Err(e) => {
                            self.logger.warn(format_args!(
                                "FindItem sample of \"{}\" failed: {e}; treating it as mail, and vanished folders are kept until a complete listing",
                                folder.display_name
                            ));
                            listing = Enumerated::Partial;
                            FolderClass::Unknown
                        }
                    };
                }
                let kind = match class {
                    FolderClass::Calendar => "calendar",
                    FolderClass::Contacts => "contacts",
                    FolderClass::Mail | FolderClass::Skipped | FolderClass::Unknown => "mail",
                };
                let name = &folder.display_name;
                if classless {
                    self.logger.note(format_args!(
                        "folder \"{name}\" has no FolderClass; importing it as {kind}"
                    ));
                } else {
                    self.logger.note(format_args!(
                        "folder \"{name}\" has an unrecognized FolderClass \"{}\"; importing it as {kind}",
                        folder.folder_class
                    ));
                }
            }
            let bucket = match (self.mailbox_kind, class) {
                (_, FolderClass::Mail | FolderClass::Unknown) => &mut mail,
                (MailboxKind::Archive, _) | (_, FolderClass::Skipped) => continue,
                (_, FolderClass::Calendar) => &mut calendar,
                (_, FolderClass::Contacts) => &mut contacts,
            };
            bucket.push(ClassifiedFolder {
                folder,
                kind: class,
            });
        }
        FolderPlan::reparent_under_mail(&mut mail, &parents);
        Ok(FolderPlan {
            mail,
            calendar,
            contacts,
            well_known_roles,
            root_folder_id: self.root_folder_id()?,
            mailbox_kind: self.mailbox_kind,
            listing,
            find_folder,
        })
    }

    fn sample_kind(&self, folder: &FolderEntry) -> Result<FolderClass, EwsError> {
        let request = EwsRequest::FindItem {
            parent: FolderRef::Concrete(&folder.folder_id),
            traversal: Traversal::Shallow,
            offset: 0,
            page_size: CLASS_SAMPLE_SIZE,
        };
        let resp = self.client.call(self.url, &request)?;
        let found = FindItemResponse::parse(&resp.body)?;
        Ok(FolderClass::from_item_classes(
            found
                .items
                .iter()
                .filter_map(|item| item.item_class.as_deref()),
        ))
    }

    fn well_known_roles(&self) -> Result<WellKnownRoles, EwsError> {
        if self.mailbox_kind != MailboxKind::Primary {
            return Ok(WellKnownRoles::default());
        }
        let folders = WELL_KNOWN_ROLES.map(|(id, _)| FolderRef::distinguished(id, self.mailbox));
        let request = EwsRequest::GetFolder {
            folders: &folders,
            shape: FolderShape::IdOnly,
        };
        let messages = match self.client.call(self.url, &request) {
            Ok(resp) => {
                ResponseMessage::parse_all(&resp.body, GET_FOLDER_RESPONSE).unwrap_or_default()
            }
            Err(e) => {
                self.logger.progress(format_args!(
                    "GetFolder for distinguished ids failed: {e}; only archived roles are kept"
                ));
                Vec::new()
            }
        };
        Ok(WellKnownRoles::read(&messages))
    }

    fn root_folder_id(&self) -> Result<String, EwsError> {
        let request = EwsRequest::GetFolder {
            folders: &[FolderRef::distinguished(
                self.mailbox_kind.distinguished_root(),
                self.mailbox,
            )],
            shape: FolderShape::IdOnly,
        };
        let resp = self.client.call(self.url, &request)?;
        Ok(FolderEntry::parse_get_response(&resp.body)?
            .into_iter()
            .next()
            .map(|e| e.folder_id.id)
            .unwrap_or_default())
    }
}

impl WellKnownRoles {
    fn read(messages: &[ResponseMessage]) -> WellKnownRoles {
        let mut roles = WellKnownRoles::default();
        if messages.len() != WELL_KNOWN_ROLES.len() {
            roles
                .unanswered
                .extend(WELL_KNOWN_ROLES.iter().map(|&(_, role)| role));
            return roles;
        }
        for (&(_, role), answer) in WELL_KNOWN_ROLES.iter().zip(messages) {
            let folder = Some(answer)
                .filter(|message| message.success)
                .and_then(|message| FolderEntry::parse_inner(&message.inner_xml).ok().flatten())
                .map(|entry| entry.folder_id.id)
                .filter(|id| !id.is_empty());
            if let Some(folder) = folder {
                roles.found.insert(folder, role);
            } else if !answer.response_code.names_no_folder() {
                roles.unanswered.push(role);
            }
        }
        roles
    }
}

impl<'r> FolderRecord<'r> {
    fn new(
        kind: ItemKind,
        name: &'r str,
        parent: Option<LocalId>,
        role: Option<&'r str>,
    ) -> FolderRecord<'r> {
        match kind {
            ItemKind::Message => FolderRecord::Mailbox(MailboxRecord {
                name,
                parent,
                role: role.map(MailboxRole::source),
                sort_order: 0,
                subscribed: Subscribed::Yes,
            }),
            ItemKind::Event => FolderRecord::Calendar(CalendarRecord {
                name,
                description: None,
                color: None,
                sort_order: 0,
                subscribed: Subscribed::Yes,
                is_visible: true,
                is_default: false,
                include_in_availability: AVAILABILITY_ALL,
                default_alerts_with_time: None,
                default_alerts_without_time: None,
                time_zone: None,
            }),
            ItemKind::Contact => FolderRecord::AddressBook(AddressBookRecord {
                name,
                description: None,
                sort_order: 0,
                is_default: false,
                subscribed: Subscribed::Yes,
            }),
        }
    }

    fn insert(&self, store: Store<'_>) -> rusqlite::Result<LocalId> {
        match self {
            FolderRecord::Mailbox(r) => store.mailboxes().insert(r),
            FolderRecord::Calendar(r) => store.calendars().insert(r),
            FolderRecord::AddressBook(r) => store.address_books().insert(r),
        }
    }

    fn update(&self, store: Store<'_>, id: LocalId) -> rusqlite::Result<Write> {
        match self {
            FolderRecord::Mailbox(r) => store.mailboxes().update(id, r),
            FolderRecord::Calendar(r) => store.calendars().update(id, r),
            FolderRecord::AddressBook(r) => store.address_books().update(id, r),
        }
    }
}

impl EwsCoordinator<'_> {
    pub fn reconcile_folders(
        &self,
        kind: ItemKind,
        plan: &FolderPlan,
        folder_counts: &mut TypeCounts,
        item_counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let container = kind.container();
        let ids = self.ids();
        let local = ids.all(container).map_err(Error::partial)?;
        if kind == ItemKind::Message && plan.find_folder == Enumerated::Partial {
            folder_counts.failed += 1;
        }
        let folders = FolderPlan::parents_first(kind.folders(plan));
        let mut placed: HashMap<&str, LocalId> = local
            .iter()
            .map(|(id, row)| (id.as_str(), row.local_id))
            .collect();
        let archived_archive = match kind {
            ItemKind::Message => self
                .store
                .mailboxes()
                .with_role(ARCHIVE_ROLE)
                .map_err(Error::partial)?,
            ItemKind::Contact | ItemKind::Event => None,
        };
        for folder in &folders {
            let id = folder.folder.folder_id.id.as_str();
            let existing = local.get(id);
            if folder.kind == FolderClass::Unknown {
                folder_counts.failed += 1;
            }
            let (parent, role) = match kind {
                ItemKind::Message => {
                    let role = match plan.well_known_roles.found.get(id) {
                        Some(&role) => Some(role),
                        None => self.held_role(plan, folder, existing, folder_counts)?,
                    };
                    if role.is_none()
                        && existing.is_some_and(|row| Some(row.local_id) == archived_archive)
                    {
                        self.items.options.logger.warn(format_args!(
                            "\"{}\" loses its archived archive role: the archive folder role is not carried from Exchange, so it stays a plain folder",
                            folder.folder.display_name
                        ));
                    }
                    (plan.parent_of(folder, &placed), role)
                }
                ItemKind::Contact | ItemKind::Event => (None, None),
            };
            let record = FolderRecord::new(kind, &folder.folder.display_name, parent, role);
            let local_id = self.upsert_folder(kind, folder, existing, &record, folder_counts)?;
            placed.insert(id, local_id);
        }
        if plan.listing == Enumerated::Partial {
            return Ok(());
        }

        let on_server: HashSet<&str> = folders
            .iter()
            .map(|f| f.folder.folder_id.id.as_str())
            .collect();
        let mut vanished: Vec<(&str, LocalId)> = local
            .iter()
            .filter(|(id, _)| !on_server.contains(id.as_str()))
            .map(|(id, row)| (id.as_str(), row.local_id))
            .collect();
        if vanished.is_empty() {
            return Ok(());
        }
        let mut tree = ParentMap::with_capacity(DanglingParent::Ignored, local.len());
        tree.extend(
            local
                .values()
                .map(|row| (row.item_id.as_str(), Some(row.folder_id.as_str()))),
        );
        tree.children_first(&mut vanished, |(id, _)| id);
        let mut children = Vec::new();
        for (folder_id, _) in &vanished {
            children.extend(
                ids.items_in(kind.item(), folder_id)
                    .map_err(Error::partial)?
                    .into_iter()
                    .map(|row| (row.item_id, row.local_id)),
            );
        }
        self.sweep(kind.item(), &children, item_counts)?;
        if plan.offers(kind) {
            self.sweep_covered(container, &vanished, folder_counts)
        } else {
            self.sweep(container, &vanished, folder_counts)
        }
    }

    fn held_role(
        &self,
        plan: &FolderPlan,
        folder: &ClassifiedFolder,
        existing: Option<&FolderRow>,
        counts: &mut TypeCounts,
    ) -> Result<Option<&'static str>, Error> {
        let unanswered = &plan.well_known_roles.unanswered;
        let Some(row) = existing.filter(|_| !unanswered.is_empty()) else {
            return Ok(None);
        };
        let facts = self
            .store
            .mailboxes()
            .facts(row.local_id)
            .map_err(Error::partial)?;
        let Some(archived) = facts.and_then(|facts| facts.role) else {
            return Ok(None);
        };
        let held = unanswered.iter().copied().find(|role| *role == archived);
        if let Some(role) = held {
            self.items.options.logger.warn(format_args!(
                "the server gave no answer for the {role} folder; \"{}\" keeps its archived role",
                folder.folder.display_name
            ));
            counts.failed += 1;
        }
        Ok(held)
    }

    fn upsert_folder(
        &self,
        kind: ItemKind,
        folder: &ClassifiedFolder,
        existing: Option<&FolderRow>,
        record: &FolderRecord<'_>,
        counts: &mut TypeCounts,
    ) -> Result<LocalId, Error> {
        let container = kind.container();
        let entry = &folder.folder;
        let mut staged = TypeCounts::default();
        let tx = self.store.begin().map_err(Error::partial)?;
        let store = tx.store();
        let ids = self.ids_in(store);
        let local_id = match existing {
            Some(row) => {
                let write = record.update(store, row.local_id).map_err(Error::partial)?;
                ids.update_change_key(container, &entry.folder_id.id, &entry.folder_id.change_key)
                    .map_err(Error::partial)?;
                Upserted::from(write).count_listed(&mut staged);
                row.local_id
            }
            None => {
                let id = record.insert(store).map_err(Error::partial)?;
                ids.insert(
                    container,
                    entry.parent_id.as_deref().unwrap_or(""),
                    &entry.folder_id.id,
                    &entry.folder_id.change_key,
                    id,
                )
                .map_err(Error::partial)?;
                Upserted::Created.count_listed(&mut staged);
                id
            }
        };
        tx.commit().map_err(Error::partial)?;
        counts.add(&staged);
        Ok(local_id)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/ews/folders/tests.rs"]
mod tests;
