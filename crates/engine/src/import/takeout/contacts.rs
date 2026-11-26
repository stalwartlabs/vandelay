/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;
use std::path::Path;

use crate::archive::ids::takeout::TakeoutIds;
use crate::archive::rows::{AddressBookRecord, ContactCardRecord, Subscribed};
use crate::archive::{LocalId, Store};
use crate::error::Error;
use crate::import::{Progress, Upserted};
use crate::logging::Logger;
use crate::sync::TypeCounts;
use crate::sync::calcard::JsContact;
use crate::types::ObjectType;

pub const DEFAULT_ADDRESS_BOOK: &str = "Imported";

pub struct VCardFile;

impl VCardFile {
    pub fn load(path: &Path, card_counts: &mut TypeCounts, logger: &Logger) -> Vec<String> {
        match fs::read_to_string(path) {
            Ok(text) => VCardFile::split(&text),
            Err(e) => {
                logger.warn(format_args!("cannot read {}: {e}", path.display()));
                card_counts.failed += 1;
                Vec::new()
            }
        }
    }

    fn split(text: &str) -> Vec<String> {
        let mut chunks: Vec<String> = Vec::new();
        let mut current: Option<String> = None;
        for raw_line in text.lines() {
            let line = raw_line.trim_end_matches('\r');
            if VCardFile::starts_with_ignore_case(line, "BEGIN:VCARD") {
                current = Some(String::new());
            }
            if let Some(buf) = current.as_mut() {
                buf.push_str(line);
                buf.push('\n');
            }
            if VCardFile::starts_with_ignore_case(line, "END:VCARD")
                && let Some(buf) = current.take()
            {
                chunks.push(buf);
            }
        }
        chunks
    }

    fn starts_with_ignore_case(line: &str, prefix: &str) -> bool {
        line.as_bytes()
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
    }
}

pub struct ContactWriter<'a> {
    pub store: Store<'a>,
    pub ids: TakeoutIds<'a>,
    pub book: &'a mut Option<LocalId>,
    pub book_counts: &'a mut TypeCounts,
    pub card_counts: &'a mut TypeCounts,
    pub progress: &'a mut Progress,
    pub logger: &'a Logger,
}

impl ContactWriter<'_> {
    pub fn write(&mut self, path: &Path, chunks: &[String]) -> Result<(), Error> {
        let book = match *self.book {
            Some(id) => id,
            None => {
                let id = self.ensure_default_address_book()?;
                *self.book = Some(id);
                id
            }
        };
        for (ordinal, chunk) in chunks.iter().enumerate() {
            if let Err(e) = self.write_card(book, chunk) {
                self.logger.warn(format_args!(
                    "cannot store vCard {ordinal} of {}: {e}",
                    path.display()
                ));
                self.card_counts.failed += 1;
            }
            self.progress.advance(self.logger, chunk.len() as u64);
        }
        Ok(())
    }

    fn ensure_default_address_book(&mut self) -> Result<LocalId, Error> {
        if let Some(id) = self
            .ids
            .local_id(ObjectType::AddressBook, DEFAULT_ADDRESS_BOOK)?
        {
            return Ok(id);
        }
        let id = self.store.address_books().insert(&AddressBookRecord {
            name: DEFAULT_ADDRESS_BOOK,
            description: None,
            sort_order: 0,
            is_default: false,
            subscribed: Subscribed::Yes,
        })?;
        self.ids
            .insert(ObjectType::AddressBook, DEFAULT_ADDRESS_BOOK, id)?;
        self.book_counts.created += 1;
        self.book_counts.fetched += 1;
        Ok(id)
    }

    fn write_card(&mut self, book: LocalId, chunk: &str) -> Result<(), Error> {
        let card = JsContact::from_vcard(chunk, chunk)
            .map_err(|e| Error::Partial(format!("vCard parse: {e}")))?;
        let data = card.data.to_string();
        let record = ContactCardRecord {
            uid: &card.uid,
            address_books: &[book],
            data: &data,
        };
        let cards = self.store.contact_cards();
        if let Some(local) = self.ids.local_id(ObjectType::ContactCard, &card.uid)? {
            Upserted::from(cards.update(local, &record)?).count(self.card_counts);
            return Ok(());
        }
        let local = cards.insert(&record)?;
        self.ids.insert(ObjectType::ContactCard, &card.uid, local)?;
        Upserted::Created.count(self.card_counts);
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/takeout/contacts/tests.rs"]
mod tests;
