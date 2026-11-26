/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::archive::rows::EmailRecord;
use crate::error::Error;
use crate::exchange::ews::parse::{Base64Content, MessageItem};
use crate::exchange::ews::types::ItemClass;
use crate::import::Upserted;
use crate::sync::TypeCounts;
use crate::sync::dates::Rfc3339;
use crate::sync::emailmeta::EmailMeta;
use crate::sync::keywords::{Keywords, MessageFlags};
use crate::types::ObjectType;

use super::coordinator::EwsCoordinator;
use super::folder_sync::Placement;
use super::items::EnumerationOutcome;

const FLAGGED: &str = "Flagged";

impl EwsCoordinator<'_> {
    pub fn import_message(
        &self,
        xml: &str,
        at: &Placement<'_>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let item =
            MessageItem::parse(xml).map_err(|e| Error::Partial(format!("unparsable item: {e}")))?;
        if item.id.id.is_empty() {
            counts.failed += 1;
            return Ok(());
        }
        let logger = &self.items.options.logger;
        let bytes = match item
            .mime_content
            .as_deref()
            .map(|mime| Base64Content(mime).decode())
        {
            Some(Ok(bytes)) if !bytes.is_empty() => bytes,
            Some(Err(e)) => {
                counts.failed += 1;
                logger.warn(format_args!(
                    "message {} MimeContent base64 decode failed: {e}",
                    item.id.id
                ));
                return Ok(());
            }
            None | Some(Ok(_)) => {
                counts.failed += 1;
                logger.warn(format_args!(
                    "message {} has no MimeContent; the next run reads it again",
                    item.id.id
                ));
                return Ok(());
            }
        };
        let meta = EmailMeta::from_blob(&bytes);
        let message_match = meta.index.to_json();
        let keywords = item.keywords().to_json();
        let mailboxes = [at.folder];
        let normalised = item
            .date_time_received
            .as_deref()
            .and_then(Rfc3339::normalise);
        let header_date;
        let received_at = match normalised.as_deref() {
            Some(received) => received,
            None => {
                header_date = meta.date.as_deref().and_then(Rfc3339::normalise);
                let (received, from) = match header_date.as_deref() {
                    Some(date) => (date, "its Date header"),
                    None => (Rfc3339::EPOCH, "the epoch"),
                };
                logger.warn(format_args!(
                    "message {} in folder {} has no usable DateTimeReceived; using {from} as the received date",
                    item.id.id, at.folder_id
                ));
                received
            }
        };

        let mut staged = TypeCounts::default();
        let tx = self.store.begin().map_err(Error::partial)?;
        let store = tx.store();
        let ids = self.ids_in(store);
        let record = EmailRecord {
            blob: store.blobs().intern(&bytes).map_err(Error::partial)?,
            received_at,
            mailboxes: &mailboxes,
            keywords: &keywords,
            message_match: Some(&message_match),
        };
        match at.existing.get(&item.id.id) {
            Some(&id) => {
                let write = store.emails().update(id, &record).map_err(Error::partial)?;
                ids.update_change_key(ObjectType::Email, &item.id.id, &item.id.change_key)
                    .map_err(Error::partial)?;
                Upserted::from(write).count(&mut staged);
            }
            None => {
                let id = store.emails().insert(&record).map_err(Error::partial)?;
                ids.insert(
                    ObjectType::Email,
                    at.folder_id,
                    &item.id.id,
                    &item.id.change_key,
                    id,
                )
                .map_err(Error::partial)?;
                Upserted::Created.count(&mut staged);
            }
        }
        tx.commit().map_err(Error::partial)?;
        counts.add(&staged);
        Ok(())
    }
}

impl MessageItem {
    fn keywords(&self) -> Keywords {
        let mut keywords = MessageFlags {
            read: self.is_read == Some(true),
            draft: self.is_draft == Some(true),
            flagged: self.flag_status.as_deref() == Some(FLAGGED),
        }
        .keywords();
        for category in &self.categories {
            keywords.push_category(category);
        }
        keywords
    }
}

impl EnumerationOutcome {
    pub fn drop_non_mail(&mut self) -> Vec<(String, u64)> {
        let mut skipped: Vec<(String, u64)> = Vec::new();
        self.items.retain(|item| {
            let Some(class) = item
                .item_class
                .as_deref()
                .filter(|c| ItemClass(c).is_non_mail())
            else {
                return true;
            };
            match skipped
                .iter_mut()
                .find(|(c, _)| c.eq_ignore_ascii_case(class))
            {
                Some((_, n)) => *n += 1,
                None => skipped.push((class.to_owned(), 1)),
            }
            false
        });
        skipped
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/ews/messages/tests.rs"]
mod tests;
