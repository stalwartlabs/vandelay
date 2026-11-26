/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::mem;

use crate::archive::sources::SourceKey;
use crate::archive::{SourceId, Store};
use crate::error::Error;
use crate::logging::Logger;
use crate::net::http::LoggedUrl;
use crate::sync::{Summary, SummaryType};
use crate::types::ObjectType;

const PURGE_ORDER: [ObjectType; 5] = [
    ObjectType::CalendarEvent,
    ObjectType::ContactCard,
    ObjectType::Calendar,
    ObjectType::AddressBook,
    ObjectType::FileNode,
];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Removed {
    pub calendar_events: u64,
    pub contact_cards: u64,
    pub calendars: u64,
    pub address_books: u64,
    pub file_nodes: u64,
}

impl Removed {
    pub fn other_sources(
        store: Store<'_>,
        key: &SourceKey<'_>,
        logger: &Logger,
    ) -> Result<Removed, Error> {
        let others = store.sources().others(key)?;
        let mut removed = Removed::default();
        if others.is_empty() {
            return Ok(removed);
        }
        let tx = store.begin()?;
        for other in &others {
            removed.remove_source(tx.store(), other.id)?;
            logger.info(format_args!(
                "Removed the {} source {} (account {})",
                key.kind.label(),
                other.url,
                LoggedUrl(&other.account_id)
            ));
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn add_to(mut self, summary: &mut Summary) {
        for (ty, counts) in &mut summary.per_type {
            if let SummaryType::Object(ty) = *ty
                && let Some(n) = self.slot(ty)
            {
                counts.deleted += mem::take(n);
            }
        }
    }

    fn remove_source(&mut self, store: Store<'_>, source: SourceId) -> rusqlite::Result<()> {
        let ids = store.dav_ids(source);
        for ty in PURGE_ORDER {
            let n = ids.purge(ty)?;
            if let Some(slot) = self.slot(ty) {
                *slot += n;
            }
        }
        store.sources().delete(source)
    }

    fn slot(&mut self, ty: ObjectType) -> Option<&mut u64> {
        match ty {
            ObjectType::CalendarEvent => Some(&mut self.calendar_events),
            ObjectType::ContactCard => Some(&mut self.contact_cards),
            ObjectType::Calendar => Some(&mut self.calendars),
            ObjectType::AddressBook => Some(&mut self.address_books),
            ObjectType::FileNode => Some(&mut self.file_nodes),
            _ => None,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/dav/replace/tests.rs"]
mod tests;
