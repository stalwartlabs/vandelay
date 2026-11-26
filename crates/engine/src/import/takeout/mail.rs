/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::io;
use std::path::Path;

use crate::archive::ids::takeout::TakeoutIds;
use crate::archive::rows::{EmailRecord, MailboxRecord, MailboxRole, Subscribed, Write};
use crate::archive::{LocalId, Store};
use crate::error::Error;
use crate::imap::automap::Automap;
use crate::import::Progress;
use crate::logging::Counted;
use crate::logging::Logger;
use crate::sync::TypeCounts;
use crate::sync::emailmeta::EmailMeta;
use crate::types::ObjectType;

use super::labels::{GmailLabels, LabelClassification, LabelLanguage, Role, TRASH};
use super::mbox::Message;

const DEFAULT_MAILBOX: &str = "Imported";
const SHORT_HASH: usize = 12;
const PROGRESS_TICK: u64 = 256;

pub struct RoleHolder<'m> {
    id: LocalId,
    pub path: &'m str,
    role: Role,
}

impl<'m> RoleHolder<'m> {
    pub fn find(
        store: Store<'_>,
        mailboxes: &'m HashMap<String, LocalId>,
        role: Role,
    ) -> Result<Option<Self>, Error> {
        let Some(id) = store.mailboxes().with_role(role)? else {
            return Ok(None);
        };
        Ok(mailboxes
            .iter()
            .find_map(|(path, &own)| (own == id).then_some(path.as_str()))
            .map(|path| RoleHolder { id, path, role }))
    }

    pub fn clear(&self, store: Store<'_>) -> Result<(), Error> {
        store.mailboxes().clear_role(self.id)?;
        Ok(())
    }

    pub fn report_cleared(self, counts: &mut TypeCounts, logger: &Logger) {
        let RoleHolder { path, role, .. } = self;
        counts.updated += 1;
        logger.warn(format_args!(
            "\"{path}\" is not the {role} label of this export; it no longer has the {role} role"
        ));
    }
}

pub struct MailWriter<'a> {
    pub store: Store<'a>,
    pub ids: TakeoutIds<'a>,
    pub automap: Automap,
    pub language: LabelLanguage,
    pub fallback: &'a str,
    pub mailboxes: &'a mut HashMap<String, LocalId>,
    pub mailbox_counts: &'a mut TypeCounts,
    pub email_counts: &'a mut TypeCounts,
    pub progress: &'a mut Progress,
    pub logger: &'a Logger,
}

impl MailWriter<'_> {
    pub fn fallback_mailbox(path: &Path) -> &str {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(DEFAULT_MAILBOX)
    }

    pub fn write_all(&mut self, path: &Path, messages: impl Iterator<Item = io::Result<Message>>) {
        let logger = self.logger;
        let mut processed: u64 = 0;
        for message in messages {
            let message = match message {
                Ok(message) => message,
                Err(e) => {
                    logger.warn(format_args!("cannot read {}: {e}", path.display()));
                    self.email_counts.failed += 1;
                    break;
                }
            };
            match self.write_message(&message) {
                Ok(()) => {
                    processed += 1;
                    if processed.is_multiple_of(PROGRESS_TICK) {
                        logger.progress(format_args!(
                            "{}: {} processed",
                            path.display(),
                            Counted::new(processed, "message", "messages")
                        ));
                    }
                }
                Err(e) => {
                    logger.warn(format_args!(
                        "cannot import a message from {}: {e}",
                        path.display()
                    ));
                    self.email_counts.failed += 1;
                }
            }
            self.progress
                .advance(logger, message.contents().len() as u64);
        }
    }

    fn write_message(&mut self, message: &Message) -> Result<(), Error> {
        let bytes = message.contents();
        let hash = blake3::hash(bytes).to_hex();
        let msg_hash = hash.as_str();
        let short = msg_hash.get(..SHORT_HASH).unwrap_or(msg_hash);

        let header = GmailLabels::header(bytes);
        let tokens = header
            .as_deref()
            .map(GmailLabels::parse)
            .unwrap_or_default();
        let mailboxes = &*self.mailboxes;
        let mut classification = LabelClassification::classify(&tokens, self.language, |label| {
            mailboxes.contains_key(label)
        });
        if classification.mailboxes.is_empty() {
            let fallback = match self.fallback.trim() {
                "" => DEFAULT_MAILBOX,
                fallback => fallback,
            };
            if header.is_some() {
                self.logger.warn(format_args!(
                    "message {short} has an empty X-Gmail-Labels header; filed under \"{fallback}\""
                ));
            } else {
                self.logger.warn(format_args!(
                    "message {short} has no X-Gmail-Labels header; filed under \"{fallback}\""
                ));
            }
            classification.mailboxes.push(fallback.to_owned());
        }
        if classification.opened_won_over_unread {
            self.logger.warn(format_args!(
                "message {short} is labelled both Opened and Unread; marked as seen"
            ));
        }

        let mut mailbox_ids: Vec<LocalId> = Vec::with_capacity(classification.mailboxes.len());
        for path in &classification.mailboxes {
            mailbox_ids.push(self.ensure_mailbox(path)?);
        }
        mailbox_ids.sort_unstable();
        mailbox_ids.dedup();
        let keywords = classification.keywords.to_json();

        let emails = self.store.emails();
        if let Some(local) = self.ids.local_id(ObjectType::Email, msg_hash)? {
            match emails.update_placement(local, &mailbox_ids, &keywords)? {
                Write::Changed => self.email_counts.updated += 1,
                Write::Unchanged => {}
            }
            return Ok(());
        }

        let blob = self.store.blobs().intern(bytes)?;
        let EmailMeta { index, date } = EmailMeta::from_blob(bytes);
        let message_match = index.to_json();
        let received_at = message.received_at(date);
        let local = emails.insert(&EmailRecord {
            blob,
            received_at: &received_at,
            mailboxes: &mailbox_ids,
            keywords: &keywords,
            message_match: Some(&message_match),
        })?;
        self.ids.insert(ObjectType::Email, msg_hash, local)?;
        self.email_counts.created += 1;
        self.email_counts.fetched += 1;
        Ok(())
    }

    fn ensure_mailbox(&mut self, path: &str) -> Result<LocalId, Error> {
        if let Some(&id) = self.mailboxes.get(path) {
            return Ok(id);
        }
        if let Some(id) = self.ids.local_id(ObjectType::Mailbox, path)? {
            self.mailboxes.insert(path.to_owned(), id);
            return Ok(id);
        }
        let (parent, leaf) = match path.rsplit_once('/') {
            Some((parent, leaf)) => (Some(self.ensure_mailbox(parent)?), leaf),
            None => (None, path),
        };
        if self.language.regional_trash() == Some(path)
            && let Some(held) = RoleHolder::find(self.store, self.mailboxes, TRASH)?
        {
            held.clear(self.store)?;
            held.report_cleared(self.mailbox_counts, self.logger);
        }
        let role = self.language.role(path, self.automap, |label| {
            self.mailboxes.contains_key(label)
        });
        let id = self.store.mailboxes().insert(&MailboxRecord {
            name: leaf,
            parent,
            role: role.map(MailboxRole::source),
            sort_order: 0,
            subscribed: Subscribed::Yes,
        })?;
        self.ids.insert(ObjectType::Mailbox, path, id)?;
        self.mailboxes.insert(path.to_owned(), id);
        self.mailbox_counts.created += 1;
        self.mailbox_counts.fetched += 1;
        Ok(id)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/takeout/mail/tests.rs"]
mod tests;
