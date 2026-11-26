/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::mem;

use serde_json::Value;

use crate::archive::rows::EmailRecord;
use crate::error::Error;
use crate::exchange::graph::client::Accept;
use crate::exchange::graph::error::GraphError;
use crate::import::{Enumerated, Upserted};
use crate::logging::Counted;
use crate::sync::TypeCounts;
use crate::sync::dates::Rfc3339;
use crate::sync::diff::IdDiff;
use crate::sync::emailmeta::EmailMeta;
use crate::sync::keywords::{Keywords, MessageFlags};
use crate::sync::pool::Pool;
use crate::types::ObjectType;

use super::body_weight;
use super::coordinator::{CHUNK_SIZE, GraphCoordinator};
use super::folders::GraphFolder;

const FLAGGED: &str = "flagged";

struct Wanted {
    id: String,
    keywords: String,
    received_at: Option<String>,
}

#[derive(Clone, Copy)]
struct MessageStub<'v>(&'v Value);

impl MessageStub<'_> {
    fn is(self, key: &str) -> bool {
        self.0.get(key).and_then(Value::as_bool) == Some(true)
    }

    fn keywords(self) -> Keywords {
        let mut keywords = MessageFlags {
            read: self.is("isRead"),
            draft: self.is("isDraft"),
            flagged: self
                .0
                .get("flag")
                .and_then(|f| f.get("flagStatus"))
                .and_then(Value::as_str)
                == Some(FLAGGED),
        }
        .keywords();
        if let Some(categories) = self.0.get("categories").and_then(Value::as_array) {
            for category in categories.iter().filter_map(Value::as_str) {
                keywords.push_category(category);
            }
        }
        keywords
    }

    fn received_at(self) -> Option<String> {
        self.0
            .get("receivedDateTime")?
            .as_str()
            .and_then(Rfc3339::normalise)
    }
}

impl GraphCoordinator<'_> {
    pub fn reconcile_messages(
        &self,
        folders: &[GraphFolder],
        listed: Enumerated,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let local = self.known(ObjectType::Email)?;
        let mut server_total: HashSet<String> = HashSet::new();
        let mut any_failure = listed == Enumerated::Partial;

        for folder in folders {
            self.options.checkpoint(self.store.connection())?;
            let url = self
                .endpoints
                .folder_messages_ids(&folder.graph_id, self.top);
            let stubs = match self.client.collect_all_values(&url, &[]) {
                Ok(stubs) => stubs,
                Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(e) => {
                    self.options.logger.warn(format_args!(
                        "mailbox {} enumeration failed: {e}",
                        folder.graph_id
                    ));
                    counts.failed += 1;
                    any_failure = true;
                    continue;
                }
            };
            self.options.logger.progress(format_args!(
                "Mailbox {}: {} listed",
                folder.graph_id,
                Counted::new(stubs.len() as u64, "email", "emails")
            ));
            let mut wanted: Vec<Wanted> = Vec::new();
            for stub in &stubs {
                let Some(id) = stub.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if local.contains_key(id) {
                    server_total.insert(id.to_owned());
                } else if server_total.insert(id.to_owned()) {
                    let stub = MessageStub(stub);
                    wanted.push(Wanted {
                        id: id.to_owned(),
                        keywords: stub.keywords().to_json(),
                        received_at: stub.received_at(),
                    });
                }
            }
            if !wanted.is_empty() {
                self.fetch_messages(folder, &wanted, counts)?;
            }
        }

        if any_failure {
            self.options.logger.warn(format_args!(
                "vanished emails not removed: one or more mailboxes failed to enumerate; \
                 a clean re-run will reconcile deletions"
            ));
            return Ok(());
        }
        let vanished = IdDiff::compute(server_total, &local).vanished;
        self.sweep(ObjectType::Email, &vanished, counts)
    }

    fn fetch_messages(
        &self,
        folder: &GraphFolder,
        wanted: &[Wanted],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let client = self.client.clone();
        let endpoints = self.endpoints.clone();
        let pool: Pool<String, (String, Result<Vec<u8>, GraphError>)> =
            Pool::new(self.workers, self.client.cancel(), move |id: String| {
                let result = client
                    .get_with_prefer(&endpoints.message_mime(&id), Accept::Text, &[])
                    .map(|response| response.body);
                (id, result)
            })
            .metered(&self.options.logger, ObjectType::Email.into(), body_weight);
        for w in wanted {
            pool.submit(w.id.clone());
        }
        let by_id: HashMap<&str, &Wanted> = wanted.iter().map(|w| (w.id.as_str(), w)).collect();
        let mailboxes = [folder.local_id];
        let mut batch = None;
        let mut staged = TypeCounts::default();
        let mut in_batch = 0usize;
        for _ in 0..wanted.len() {
            let Ok((graph_id, result)) = pool.recv() else {
                break;
            };
            let bytes = match result {
                Ok(bytes) => bytes,
                Err(GraphError::Vanished) => {
                    counts.skipped += 1;
                    continue;
                }
                Err(GraphError::Cancelled(_)) => continue,
                Err(e) => {
                    counts.failed += 1;
                    self.options
                        .logger
                        .warn(format_args!("email {graph_id} fetch failed: {e}"));
                    continue;
                }
            };
            let tx = match batch.take() {
                Some(tx) => tx,
                None => self.store.begin()?,
            };
            let store = tx.store();
            let meta = EmailMeta::from_blob(&bytes);
            let stub = by_id.get(graph_id.as_str());
            let header_date;
            let received_at = match stub.and_then(|w| w.received_at.as_deref()) {
                Some(at) => at,
                None => {
                    header_date = meta.date.as_deref().and_then(Rfc3339::normalise);
                    let (at, from) = match header_date.as_deref() {
                        Some(date) => (date, "its Date header"),
                        None => (Rfc3339::EPOCH, "the epoch"),
                    };
                    self.options.logger.warn(format_args!(
                        "email {graph_id} has no usable receivedDateTime; using {from} as the received date"
                    ));
                    at
                }
            };
            let message_match = meta.index.to_json();
            let id = store.emails().insert(&EmailRecord {
                blob: store.blobs().intern(&bytes)?,
                received_at,
                mailboxes: &mailboxes,
                keywords: stub.map_or("[]", |w| w.keywords.as_str()),
                message_match: Some(&message_match),
            })?;
            self.ids_in(store)
                .insert(ObjectType::Email, &graph_id, id)?;
            Upserted::Created.count(&mut staged);
            in_batch += 1;
            if in_batch >= CHUNK_SIZE {
                tx.commit()?;
                self.options.serve_tap(self.store.connection());
                counts.add(&mem::take(&mut staged));
                in_batch = 0;
            } else {
                batch = Some(tx);
            }
        }
        if let Some(tx) = batch {
            tx.commit()?;
            self.options.serve_tap(self.store.connection());
            counts.add(&staged);
        }
        self.options.cancel.check()?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/graph/messages/tests.rs"]
mod tests;
