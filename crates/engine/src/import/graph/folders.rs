/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use serde_json::Value;

use crate::archive::LocalId;
use crate::archive::rows::{
    AddressBookRecord, CalendarRecord, MailboxRecord, MailboxRole, Mailboxes, RoleOrigin,
    Subscribed,
};
use crate::error::Error;
use crate::exchange::graph::ResolvedPrincipal;
use crate::exchange::graph::calendar_map::CalendarColor;
use crate::exchange::graph::error::GraphError;
use crate::exchange::tz::ZoneId;
use crate::import::{Enumerated, Upserted};
use crate::logging::Counted;
use crate::sync::TypeCounts;
use crate::sync::diff::IdDiff;
use crate::sync::tree::{DanglingParent, ParentMap};
use crate::types::ObjectType;

use super::coordinator::{CHUNK_SIZE, GraphCoordinator, GraphImport};

const WELL_KNOWN_ROLES: [(&str, &str); 6] = [
    ("inbox", "inbox"),
    ("drafts", "drafts"),
    ("sentitems", "sent"),
    ("deleteditems", "trash"),
    ("junkemail", "junk"),
    ("archive", "archive"),
];

#[derive(Debug, Clone)]
pub struct GraphFolder {
    pub graph_id: String,
    pub local_id: LocalId,
}

struct WellKnownRoles {
    resolved: HashMap<String, &'static str>,
    unresolved: Vec<&'static str>,
}

impl WellKnownRoles {
    fn held(&self, mailboxes: Mailboxes<'_>) -> rusqlite::Result<Vec<(LocalId, &'static str)>> {
        let mut held = Vec::with_capacity(self.unresolved.len());
        for &role in &self.unresolved {
            if let Some(id) = mailboxes.with_role(role)? {
                held.push((id, role));
            }
        }
        Ok(held)
    }
}

enum ZoneRead {
    Answered(Option<String>),
    Failed,
}

#[derive(Clone, Copy)]
pub(super) struct FolderValue<'v>(pub(super) &'v Value);

impl<'v> FolderValue<'v> {
    fn str(self, key: &str) -> Option<&'v str> {
        self.0.get(key).and_then(Value::as_str)
    }

    fn id(self) -> Option<&'v str> {
        self.str("id")
    }

    fn flag(self, key: &str) -> bool {
        self.0.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    fn owner_address(self) -> Option<&'v str> {
        self.0.get("owner")?.get("address")?.as_str()
    }

    pub(super) fn is_foreign_calendar(self, mailbox: &ResolvedPrincipal) -> bool {
        !self.flag("isDefaultCalendar")
            && !self.flag("canShare")
            && (self.flag("isSharedWithMe")
                || self
                    .owner_address()
                    .is_some_and(|owner| !mailbox.is_owner(owner)))
    }
}

impl GraphCoordinator<'_> {
    pub fn reconcile_mail_folders(
        &self,
        counts: &mut TypeCounts,
    ) -> Result<(Vec<GraphFolder>, Enumerated), Error> {
        let server = GraphImport::enumerate_mail_folders(self.client, self.endpoints, self.top)?;
        self.options.logger.progress(format_args!(
            "Found {}",
            Counted::new(server.len() as u64, "mailbox", "mailboxes")
        ));
        let well_known = self.well_known_roles()?;
        let held = well_known.held(self.store.mailboxes())?;
        if !well_known.unresolved.is_empty() {
            counts.failed += 1;
        }
        let local = self.known(ObjectType::Mailbox)?;

        let mut tree = ParentMap::with_capacity(DanglingParent::Ignored, server.len());
        let mut entries: Vec<(String, Value)> = Vec::with_capacity(server.len());
        for value in server {
            let folder = FolderValue(&value);
            let Some(id) = folder.id().map(str::to_owned) else {
                continue;
            };
            tree.insert(id.clone(), folder.str("parentFolderId").map(str::to_owned));
            entries.push((id, value));
        }
        tree.parents_first(&mut entries, |(id, _)| id);
        let mut by_id: HashMap<&str, LocalId> = HashMap::with_capacity(entries.len());
        let mut out = Vec::with_capacity(entries.len());

        for chunk in entries.chunks(CHUNK_SIZE) {
            let mut staged = TypeCounts::default();
            let tx = self.store.begin()?;
            let store = tx.store();
            let mailboxes = store.mailboxes();
            for (graph_id, value) in chunk {
                let folder = FolderValue(value);
                let record = MailboxRecord {
                    name: folder.str("displayName").unwrap_or("Unnamed"),
                    parent: folder
                        .str("parentFolderId")
                        .and_then(|parent| by_id.get(parent))
                        .copied(),
                    role: match well_known.resolved.get(graph_id.as_str()) {
                        Some(&role) => Some(MailboxRole::source(role)),
                        None => local.get(graph_id).and_then(|id| {
                            held.iter()
                                .find(|(holder, _)| holder == id)
                                .map(|&(_, name)| MailboxRole {
                                    name,
                                    origin: RoleOrigin::Held,
                                })
                        }),
                    },
                    sort_order: 0,
                    subscribed: if folder.flag("isHidden") {
                        Subscribed::No
                    } else {
                        Subscribed::Yes
                    },
                };
                let local_id = match local.get(graph_id) {
                    Some(&id) => {
                        Upserted::from(mailboxes.update(id, &record)?).count_listed(&mut staged);
                        id
                    }
                    None => {
                        let id = mailboxes.insert(&record)?;
                        self.ids_in(store)
                            .insert(ObjectType::Mailbox, graph_id, id)?;
                        Upserted::Created.count_listed(&mut staged);
                        id
                    }
                };
                by_id.insert(graph_id, local_id);
                out.push(GraphFolder {
                    graph_id: graph_id.clone(),
                    local_id,
                });
            }
            tx.commit()?;
            self.options.serve_tap(self.store.connection());
            counts.add(&staged);
        }

        let listed = self.root_listed(ObjectType::Mailbox, out.len(), &local, counts);
        if listed == Enumerated::Complete {
            let mut vanished =
                IdDiff::compute(out.iter().map(|f| f.graph_id.clone()), &local).vanished;
            self.parents(ObjectType::Mailbox)?
                .children_first(&mut vanished, |(_, id)| id);
            self.sweep(ObjectType::Mailbox, &vanished, counts)?;
        }
        Ok((out, listed))
    }

    pub fn reconcile_calendars(
        &self,
        counts: &mut TypeCounts,
    ) -> Result<(Vec<GraphFolder>, Enumerated), Error> {
        let server = self
            .client
            .collect_all_values(&self.endpoints.calendars(self.top), &[])?;
        let time_zone = self.mailbox_time_zone()?;
        let local = self.known(ObjectType::Calendar)?;
        let mut kept_zones: HashMap<&str, String> = HashMap::new();
        if let ZoneRead::Failed = time_zone {
            counts.failed += 1;
            let calendars = self.store.calendars();
            for (graph_id, &id) in &local {
                if let Some(zone) = calendars.time_zone(id)? {
                    kept_zones.insert(graph_id.as_str(), zone);
                }
            }
        }
        let mut foreign = String::new();
        let mut foreign_count = 0usize;
        let records: Vec<(&str, CalendarRecord<'_>)> = server
            .iter()
            .filter_map(|value| {
                let folder = FolderValue(value);
                if folder.is_foreign_calendar(self.principal) {
                    if foreign_count > 0 {
                        foreign.push_str(", ");
                    }
                    foreign_count += 1;
                    foreign.push_str(folder.str("name").unwrap_or("Calendar"));
                    if let Some(owner) = folder.owner_address() {
                        let _ = write!(foreign, " ({owner})");
                    }
                    return None;
                }
                let graph_id = folder.id()?;
                Some((
                    graph_id,
                    CalendarRecord {
                        name: folder.str("name").unwrap_or("Calendar"),
                        description: None,
                        color: folder
                            .str("hexColor")
                            .or_else(|| folder.str("color").and_then(|c| CalendarColor(c).hex())),
                        sort_order: 0,
                        subscribed: Subscribed::Yes,
                        is_visible: true,
                        is_default: folder.flag("isDefaultCalendar"),
                        include_in_availability: "all",
                        default_alerts_with_time: None,
                        default_alerts_without_time: None,
                        time_zone: match &time_zone {
                            ZoneRead::Answered(zone) => zone.as_deref(),
                            ZoneRead::Failed => kept_zones.get(graph_id).map(String::as_str),
                        },
                    },
                ))
            })
            .collect();
        if foreign_count > 0 {
            self.options.logger.warn(format_args!(
                "{foreign_count} calendar(s) shared with this mailbox are not copied \
                 (they are copied from their owner's mailbox, if migrated): {foreign}"
            ));
        }
        let listed = self.root_listed(ObjectType::Calendar, server.len(), &local, counts);
        if listed == Enumerated::Complete {
            let vanished =
                IdDiff::compute(records.iter().map(|(id, _)| (*id).to_owned()), &local).vanished;
            self.sweep(ObjectType::Calendar, &vanished, counts)?;
        }
        let demoted = |(graph_id, record): &&(&str, CalendarRecord<'_>)| {
            !record.is_default && local.contains_key(*graph_id)
        };
        let write_order: Vec<&(&str, CalendarRecord<'_>)> = records
            .iter()
            .filter(demoted)
            .chain(records.iter().filter(|r| !demoted(r)))
            .collect();
        let mut inserted: HashMap<&str, LocalId> = HashMap::new();

        for chunk in write_order.chunks(CHUNK_SIZE) {
            let mut staged = TypeCounts::default();
            let tx = self.store.begin()?;
            let store = tx.store();
            let calendars = store.calendars();
            for &&(graph_id, ref record) in chunk {
                match local.get(graph_id) {
                    Some(&id) => {
                        Upserted::from(calendars.update(id, record)?).count_listed(&mut staged);
                    }
                    None => {
                        let id = calendars.insert(record)?;
                        self.ids_in(store)
                            .insert(ObjectType::Calendar, graph_id, id)?;
                        Upserted::Created.count_listed(&mut staged);
                        inserted.insert(graph_id, id);
                    }
                }
            }
            tx.commit()?;
            self.options.serve_tap(self.store.connection());
            counts.add(&staged);
        }

        let out: Vec<GraphFolder> = records
            .iter()
            .filter_map(|&(graph_id, _)| {
                let local_id = local
                    .get(graph_id)
                    .or_else(|| inserted.get(graph_id))
                    .copied()?;
                Some(GraphFolder {
                    graph_id: graph_id.to_owned(),
                    local_id,
                })
            })
            .collect();
        Ok((out, listed))
    }

    pub(crate) fn reconcile_address_books(
        &self,
        counts: &mut TypeCounts,
    ) -> Result<(Vec<GraphFolder>, Enumerated), Error> {
        let mut server = self
            .client
            .collect_all_values(&self.endpoints.contact_folders(self.top), &[])?;
        let mut seen: HashSet<String> = server
            .iter()
            .filter_map(|value| FolderValue(value).id())
            .map(str::to_owned)
            .collect();
        let mut default_id = None;
        let mut listed = Enumerated::Partial;
        let default = match self.default_contact_folder() {
            Ok(default) => default,
            Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
            Err(e) => {
                counts.failed += 1;
                self.options.logger.warn(format_args!(
                    "deriving the default contact folder failed: {e}"
                ));
                None
            }
        };
        if let Some(default) = default
            && let Some(id) = FolderValue(&default).id()
        {
            default_id = Some(id.to_owned());
            listed = Enumerated::Complete;
            if seen.insert(id.to_owned()) {
                server.insert(0, default);
            }
        }
        let mut frontier: Vec<String> = seen.iter().cloned().collect();
        while let Some(parent) = frontier.pop() {
            let url = self.endpoints.contact_folder_children(&parent, self.top);
            for child in self.client.collect_all_values(&url, &[])? {
                let Some(id) = FolderValue(&child).id() else {
                    continue;
                };
                if seen.insert(id.to_owned()) {
                    frontier.push(id.to_owned());
                    server.push(child);
                }
            }
        }

        let local = self.known(ObjectType::AddressBook)?;
        let mut out = Vec::with_capacity(server.len());
        for chunk in server.chunks(CHUNK_SIZE) {
            let mut staged = TypeCounts::default();
            let tx = self.store.begin()?;
            let store = tx.store();
            let books = store.address_books();
            for value in chunk {
                let folder = FolderValue(value);
                let Some(graph_id) = folder.id() else {
                    continue;
                };
                let record = AddressBookRecord {
                    name: folder.str("displayName").unwrap_or("Contacts"),
                    description: None,
                    sort_order: 0,
                    is_default: default_id.as_deref() == Some(graph_id),
                    subscribed: Subscribed::Yes,
                };
                let local_id = match local.get(graph_id) {
                    Some(&id) => {
                        Upserted::from(books.update(id, &record)?).count_listed(&mut staged);
                        id
                    }
                    None => {
                        let id = books.insert(&record)?;
                        self.ids_in(store)
                            .insert(ObjectType::AddressBook, graph_id, id)?;
                        Upserted::Created.count_listed(&mut staged);
                        id
                    }
                };
                out.push(GraphFolder {
                    graph_id: graph_id.to_owned(),
                    local_id,
                });
            }
            tx.commit()?;
            self.options.serve_tap(self.store.connection());
            counts.add(&staged);
        }

        match listed {
            Enumerated::Complete => {
                let vanished =
                    IdDiff::compute(out.iter().map(|f| f.graph_id.clone()), &local).vanished;
                self.sweep(ObjectType::AddressBook, &vanished, counts)?;
            }
            Enumerated::Partial => self.options.logger.warn(format_args!(
                "the default contact folder could not be found; vanished address books are kept \
                 until a run that finds it"
            )),
        }
        Ok((out, listed))
    }

    fn default_contact_folder(&self) -> Result<Option<Value>, GraphError> {
        match self
            .client
            .get_json(&self.endpoints.default_contact_folder())
        {
            Ok(value) if FolderValue(&value).id().is_some() => return Ok(Some(value)),
            Ok(_) => {}
            Err(e @ GraphError::Cancelled(_)) => return Err(e),
            Err(e) => self.options.logger.warn(format_args!(
                "default contact folder lookup failed ({e}); \
                 deriving it from an existing contact instead"
            )),
        }
        let Some(contact) = self
            .client
            .first_entry(&self.endpoints.any_contact_parent())?
        else {
            return Ok(None);
        };
        let Some(parent) = FolderValue(&contact).str("parentFolderId") else {
            return Ok(None);
        };
        let folder = self
            .client
            .get_json(&self.endpoints.contact_folder(parent))?;
        if FolderValue(&folder).id().is_none() {
            return Err(GraphError::Malformed(
                "derived contact folder has no id".to_owned(),
            ));
        }
        Ok(Some(folder))
    }

    fn mailbox_time_zone(&self) -> Result<ZoneRead, Error> {
        match self
            .client
            .get_json(&self.endpoints.mailbox_settings_timezone())
        {
            Ok(value) => Ok(ZoneRead::Answered(
                FolderValue(&value)
                    .str("timeZone")
                    .and_then(|zone| ZoneId(zone).iana()),
            )),
            Err(GraphError::Cancelled(_)) => Err(Error::Cancelled),
            Err(e) => {
                self.options.logger.warn(format_args!(
                    "mailbox time zone read failed: {e}; archived calendars keep their time zone"
                ));
                Ok(ZoneRead::Failed)
            }
        }
    }

    fn well_known_roles(&self) -> Result<WellKnownRoles, Error> {
        let mut out = WellKnownRoles {
            resolved: HashMap::with_capacity(WELL_KNOWN_ROLES.len()),
            unresolved: Vec::new(),
        };
        for (short_name, role) in WELL_KNOWN_ROLES {
            let url = self.endpoints.well_known_folder(short_name);
            let failure = match self.client.get_json(&url) {
                Ok(value) => match FolderValue(&value).id() {
                    Some(id) => {
                        out.resolved.insert(id.to_owned(), role);
                        continue;
                    }
                    None => GraphError::Malformed("the answer has no id".to_owned()),
                },
                Err(GraphError::Vanished) => continue,
                Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(e) => e,
            };
            self.options.logger.warn(format_args!(
                "well-known folder {short_name} lookup failed: {failure}; the archived {role} \
                 role is kept"
            ));
            out.unresolved.push(role);
        }
        Ok(out)
    }
}
