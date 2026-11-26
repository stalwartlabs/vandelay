/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::Write as _;
use std::mem;

use crate::archive::LocalId;
use crate::error::Error;
use crate::exchange::ews::parse::ResponseMessage;
use crate::exchange::ews::types::{FolderId, ResponseCode};
use crate::exchange::ews::xml::ItemShape;
use crate::import::Enumerated;
use crate::logging::Level;
use crate::logging::{Counted, Grouped, Initial};
use crate::sync::TypeCounts;
use crate::types::ObjectType;

use super::coordinator::EwsCoordinator;
use super::folders::{ClassifiedFolder, FolderPlan};
use super::items::{EnumerationMode, EnumerationOutcome, MAX_FIND_ITEM_OFFSET};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Message,
    Contact,
    Event,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Detail {
    Whole,
    Missing,
}

pub struct Placement<'p> {
    pub folder: LocalId,
    pub folder_id: &'p str,
    pub existing: &'p HashMap<String, LocalId>,
}

impl ItemKind {
    pub const ALL: [ItemKind; 3] = [ItemKind::Message, ItemKind::Contact, ItemKind::Event];

    pub fn container(self) -> ObjectType {
        match self {
            ItemKind::Message => ObjectType::Mailbox,
            ItemKind::Contact => ObjectType::AddressBook,
            ItemKind::Event => ObjectType::Calendar,
        }
    }

    pub fn item(self) -> ObjectType {
        match self {
            ItemKind::Message => ObjectType::Email,
            ItemKind::Contact => ObjectType::ContactCard,
            ItemKind::Event => ObjectType::CalendarEvent,
        }
    }

    pub fn shape(self) -> ItemShape {
        match self {
            ItemKind::Message => ItemShape::Message,
            ItemKind::Contact => ItemShape::Contact,
            ItemKind::Event => ItemShape::CalendarItem,
        }
    }

    pub fn folders(self, plan: &FolderPlan) -> &[ClassifiedFolder] {
        match self {
            ItemKind::Message => &plan.mail,
            ItemKind::Contact => &plan.contacts,
            ItemKind::Event => &plan.calendar,
        }
    }
}

impl Detail {
    pub(super) fn and(self, other: Detail) -> Detail {
        match (self, other) {
            (Detail::Whole, Detail::Whole) => Detail::Whole,
            _ => Detail::Missing,
        }
    }

    pub(super) fn change_key(self, change_key: &str) -> &str {
        match self {
            Detail::Whole => change_key,
            Detail::Missing => "",
        }
    }

    pub(super) fn count(self, counts: &mut TypeCounts) {
        if self == Detail::Missing {
            counts.failed += 1;
        }
    }
}

impl EwsCoordinator<'_> {
    pub fn reconcile_items(
        &self,
        kind: ItemKind,
        plan: &FolderPlan,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        for folder in kind.folders(plan) {
            let entry = &folder.folder;
            let Some(local) = self
                .ids()
                .local_id(kind.container(), &entry.folder_id.id)
                .map_err(Error::partial)?
            else {
                continue;
            };
            match self.reconcile_folder(kind, &entry.folder_id, &entry.display_name, local, counts)
            {
                Ok(()) => {}
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(e) => {
                    self.items.options.logger.warn(format_args!(
                        "{} \"{}\" failed: {e}",
                        kind.container().noun(),
                        entry.display_name
                    ));
                    counts.failed += 1;
                }
            }
        }
        Ok(())
    }

    fn reconcile_folder(
        &self,
        kind: ItemKind,
        folder: &FolderId,
        folder_name: &str,
        local_folder: LocalId,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let ids = self.ids();
        let prior = ids
            .sync_state(kind.container(), &folder.id)
            .map_err(Error::partial)?;
        let mut outcome = self.items.enumerate(folder, prior.as_deref())?;
        match kind {
            ItemKind::Message => self.skip_non_mail(&mut outcome, folder_name, counts),
            ItemKind::Event => outcome.items.retain(|s| {
                hashify::set_ignore_case!(s.element.as_bytes(), "calendaritem", "item")
            }),
            ItemKind::Contact => {}
        }
        let local = ids
            .items_in(kind.item(), &folder.id)
            .map_err(Error::partial)?;
        let mut plan = outcome.plan(&local);
        let logger = &self.items.options.logger;
        match kind {
            ItemKind::Message => logger.progress(format_args!(
                "{} in \"{folder_name}\": {} new, {} changed, {} vanished, {} unchanged",
                kind.item().label(),
                Grouped(plan.new.len() as u64),
                Grouped(plan.present_changed.len() as u64),
                Grouped(plan.vanished.len() as u64),
                Grouped(plan.present_unchanged as u64)
            )),
            ItemKind::Contact | ItemKind::Event => logger.progress(format_args!(
                "{} in \"{folder_name}\": {} new, {} changed, {} vanished",
                kind.item().label(),
                Grouped(plan.new.len() as u64),
                Grouped(plan.present_changed.len() as u64),
                Grouped(plan.vanished.len() as u64)
            )),
        }
        let mut vanished = mem::take(&mut plan.vanished);
        match &outcome.mode {
            EnumerationMode::Full {
                listing: Enumerated::Partial,
            } => {
                logger.warn(format_args!(
                    "{} \"{folder_name}\": FindItem stopped before the last item (an empty page or the offset cap {MAX_FIND_ITEM_OFFSET}); vanished {} are kept",
                    kind.container().noun(),
                    Initial::Lower(kind.item().label())
                ));
                vanished.clear();
                counts.failed += 1;
            }
            EnumerationMode::Repeated => {
                logger.warn(format_args!(
                    "{} \"{folder_name}\": FindItem repeated the page before, so the listing is incomplete; vanished {} are kept",
                    kind.container().noun(),
                    Initial::Lower(kind.item().label())
                ));
                vanished.clear();
                counts.failed += 1;
            }
            EnumerationMode::Full { .. } | EnumerationMode::Delta { .. } => {}
        }
        let (to_fetch, existing) = plan.into_fetch();
        if !to_fetch.is_empty() {
            let at = Placement {
                folder: local_folder,
                folder_id: &folder.id,
                existing: &existing,
            };
            let mut failed_items = 0u64;
            let fetched = self.items.for_each_fetched_item(
                self.store,
                kind,
                &to_fetch,
                &mut failed_items,
                |msg| self.import_item(kind, msg, &at, counts),
            );
            counts.failed += failed_items;
            fetched?;
        }
        self.sweep(kind.item(), &vanished, counts)?;
        if let EnumerationMode::Delta { new_sync_state, .. } = &outcome.mode {
            self.items.client.cancel().check()?;
            ids.set_sync_state(kind.container(), &folder.id, new_sync_state)
                .map_err(Error::partial)?;
        }
        Ok(())
    }

    fn import_item(
        &self,
        kind: ItemKind,
        msg: ResponseMessage,
        at: &Placement<'_>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        if !msg.success {
            if msg.response_code == ResponseCode::ItemNotFound {
                counts.skipped += 1;
                return Ok(());
            }
            counts.failed += 1;
            let logger = &self.items.options.logger;
            let noun = kind.item().noun();
            match kind {
                ItemKind::Message => logger.warn(format_args!(
                    "GetItem ({noun}) failed: {} {}",
                    msg.response_code, msg.message_text
                )),
                ItemKind::Contact | ItemKind::Event => logger.warn(format_args!(
                    "GetItem ({noun}) failed: {}",
                    msg.response_code
                )),
            }
            return Ok(());
        }
        match kind {
            ItemKind::Message => self.import_message(&msg.inner_xml, at, counts),
            ItemKind::Contact => self.import_contact(&msg.inner_xml, at, counts),
            ItemKind::Event => self.import_event(&msg.inner_xml, at, counts),
        }
    }

    pub(super) fn missing_detail(
        &self,
        what: &str,
        without: &str,
        error: Error,
    ) -> Result<Detail, Error> {
        if matches!(error, Error::Cancelled) {
            return Err(error);
        }
        self.items.options.logger.warn(format_args!(
            "{what} failed: {error}; {without}, and the next run reads it again"
        ));
        Ok(Detail::Missing)
    }

    fn skip_non_mail(
        &self,
        outcome: &mut EnumerationOutcome,
        folder_name: &str,
        counts: &mut TypeCounts,
    ) {
        let skipped = outcome.drop_non_mail();
        if skipped.is_empty() {
            return;
        }
        let total: u64 = skipped.iter().map(|(_, n)| n).sum();
        counts.skipped += total;
        let logger = &self.items.options.logger;
        if logger.enabled(Level::Default) {
            let mut summary = String::new();
            for (class, n) in &skipped {
                if !summary.is_empty() {
                    summary.push_str(", ");
                }
                let _ = write!(summary, "{} {class}", Grouped(*n));
            }
            logger.info(format_args!(
                "Skipped {} in \"{folder_name}\" ({summary})",
                Counted::new(total, "non-mail item", "non-mail items")
            ));
        }
    }
}
