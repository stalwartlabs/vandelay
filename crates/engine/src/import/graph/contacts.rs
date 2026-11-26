/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::mem;

use serde_json::{Value, json};

use crate::archive::Store;
use crate::archive::rows::ContactCardRecord;
use crate::error::Error;
use crate::exchange::graph::api::Endpoints;
use crate::exchange::graph::client::{Accept, GraphClient};
use crate::exchange::graph::contact_map::{ConvertedContact, GraphContact};
use crate::exchange::graph::error::GraphError;
use crate::import::{Enumerated, Upserted};
use crate::logging::Counted;
use crate::sync::TypeCounts;
use crate::sync::diff::IdDiff;
use crate::sync::pool::{Pool, Weight};
use crate::types::ObjectType;

use super::coordinator::{CHUNK_SIZE, ContactPhotos, GraphCoordinator};
use super::folders::GraphFolder;

const OCTET_STREAM: &str = "application/octet-stream";

#[derive(Clone, Copy)]
pub(crate) struct ImageBytes<'a>(pub(crate) &'a [u8]);

impl ImageBytes<'_> {
    pub(crate) fn media_type(self) -> Option<&'static str> {
        let bytes = self.0;
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some("image/png")
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some("image/jpeg")
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some("image/gif")
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some("image/webp")
        } else if bytes.starts_with(b"BM") {
            Some("image/bmp")
        } else {
            None
        }
    }
}

struct ContactPhoto {
    bytes: Vec<u8>,
    media_type: String,
}

impl ContactPhoto {
    fn fetch(
        client: &GraphClient,
        endpoints: &Endpoints,
        id: &str,
    ) -> Result<Option<ContactPhoto>, GraphError> {
        let response =
            match client.get_with_prefer(&endpoints.contact_photo(id), Accept::Binary, &[]) {
                Ok(response) => response,
                Err(GraphError::Vanished) => return Ok(None),
                Err(e) => return Err(e),
            };
        if response.body.is_empty() {
            return Ok(None);
        }
        let media_type = match ImageBytes(&response.body).media_type() {
            Some(sniffed) => sniffed.to_owned(),
            None => response
                .content_type
                .unwrap_or_else(|| OCTET_STREAM.to_owned()),
        };
        Ok(Some(ContactPhoto {
            bytes: response.body,
            media_type,
        }))
    }

    fn attach(&self, store: Store<'_>, card: &mut Value) -> rusqlite::Result<()> {
        let blob = store.blobs().intern(&self.bytes)?;
        if let Some(map) = card.as_object_mut() {
            map.insert(
                "media".to_owned(),
                json!({
                    "photo": {
                        "@type": "Media",
                        "kind": "photo",
                        "@blob": blob.get(),
                        "mediaType": self.media_type,
                    }
                }),
            );
        }
        Ok(())
    }
}

enum PhotoRead {
    Absent,
    Read(ContactPhoto),
    LeftOut(GraphError),
}

struct FetchedContact {
    graph_id: String,
    contact: Result<Value, GraphError>,
    photo: PhotoRead,
}

impl FetchedContact {
    fn weight(&self) -> Weight {
        Weight {
            items: 1,
            bytes: match &self.photo {
                PhotoRead::Read(photo) => photo.bytes.len() as u64,
                PhotoRead::Absent | PhotoRead::LeftOut(_) => 0,
            },
        }
    }
}

struct NewContact {
    graph_id: String,
    converted: ConvertedContact,
    photo: Option<ContactPhoto>,
}

impl GraphCoordinator<'_> {
    pub(crate) fn reconcile_contacts(
        &self,
        books: &[GraphFolder],
        listed: Enumerated,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let local = self.known(ObjectType::ContactCard)?;
        let mut server_total: HashSet<String> = HashSet::new();
        let mut any_failure = listed == Enumerated::Partial;

        for book in books {
            self.options.checkpoint(self.store.connection())?;
            let url = self
                .endpoints
                .contact_folder_contacts_ids(&book.graph_id, self.top);
            let ids = match self.client.collect_all_ids(&url, &[]) {
                Ok(ids) => ids,
                Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(e) => {
                    self.options.logger.warn(format_args!(
                        "address book {} enumeration failed: {e}",
                        book.graph_id
                    ));
                    counts.failed += 1;
                    any_failure = true;
                    continue;
                }
            };
            self.options.logger.progress(format_args!(
                "Address book {}: {} listed",
                book.graph_id,
                Counted::new(ids.len() as u64, "contact card", "contact cards")
            ));
            let mut wanted = Vec::new();
            for id in ids {
                if local.contains_key(&id) {
                    server_total.insert(id);
                } else if server_total.insert(id.clone()) {
                    wanted.push(id);
                }
            }
            if wanted.is_empty() {
                continue;
            }
            let mut converted = Vec::with_capacity(wanted.len());
            for fetched in self.fetch_contacts(wanted) {
                let graph_id = fetched.graph_id;
                match fetched.contact {
                    Ok(raw) => match GraphContact(&raw).convert() {
                        Ok(contact) => {
                            let photo = match fetched.photo {
                                PhotoRead::Read(photo) => Some(photo),
                                PhotoRead::Absent => None,
                                PhotoRead::LeftOut(e) => {
                                    counts.failed += 1;
                                    self.options.logger.warn(format_args!(
                                        "contact card {graph_id}: photo cannot be read through \
                                         Graph ({e}) and is not migrated; the card is archived \
                                         without it and is not read again"
                                    ));
                                    None
                                }
                            };
                            converted.push(NewContact {
                                graph_id,
                                converted: contact,
                                photo,
                            });
                        }
                        Err(e) => {
                            counts.failed += 1;
                            self.options.logger.warn(format_args!(
                                "contact card {graph_id} could not be converted: {e}"
                            ));
                        }
                    },
                    Err(GraphError::Vanished) => counts.skipped += 1,
                    Err(GraphError::Cancelled(_)) => {}
                    Err(e) => {
                        counts.failed += 1;
                        self.options
                            .logger
                            .warn(format_args!("contact card {graph_id} fetch failed: {e}"));
                    }
                }
            }
            self.insert_contacts(book, converted, counts)?;
        }

        if any_failure {
            self.options.logger.warn(format_args!(
                "vanished contact cards not removed: one or more address books failed to \
                 enumerate; a clean re-run will reconcile deletions"
            ));
            return Ok(());
        }
        let vanished = IdDiff::compute(server_total, &local).vanished;
        self.sweep(ObjectType::ContactCard, &vanished, counts)
    }

    fn fetch_contacts(&self, ids: Vec<String>) -> Vec<FetchedContact> {
        let client = self.client.clone();
        let endpoints = self.endpoints.clone();
        let want_photos = self.contact_photos == ContactPhotos::Fetch;
        let pool: Pool<String, FetchedContact> =
            Pool::new(self.workers, self.client.cancel(), move |id: String| {
                let (contact, photo) = match client
                    .get_json_with_prefer(&endpoints.contact(&id), &[])
                {
                    Ok(raw) if want_photos => match ContactPhoto::fetch(&client, &endpoints, &id) {
                        Ok(Some(photo)) => (Ok(raw), PhotoRead::Read(photo)),
                        Ok(None) => (Ok(raw), PhotoRead::Absent),
                        Err(e) if e.is_permanent() => (Ok(raw), PhotoRead::LeftOut(e)),
                        Err(e) => (Err(e), PhotoRead::Absent),
                    },
                    other => (other, PhotoRead::Absent),
                };
                FetchedContact {
                    graph_id: id,
                    contact,
                    photo,
                }
            })
            .metered(
                &self.options.logger,
                ObjectType::ContactCard.into(),
                FetchedContact::weight,
            );
        let total = ids.len();
        for id in ids {
            pool.submit(id);
        }
        pool.iter().take(total).collect()
    }

    fn insert_contacts(
        &self,
        book: &GraphFolder,
        mut contacts: Vec<NewContact>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let books = [book.local_id];
        for chunk in contacts.chunks_mut(CHUNK_SIZE) {
            let mut staged = TypeCounts::default();
            let tx = self.store.begin()?;
            let store = tx.store();
            for contact in chunk {
                let mut card = mem::take(&mut contact.converted.data);
                if let Some(photo) = &contact.photo {
                    photo.attach(store, &mut card)?;
                }
                let id = store.contact_cards().insert(&ContactCardRecord {
                    uid: &contact.converted.uid,
                    address_books: &books,
                    data: &card.to_string(),
                })?;
                self.ids_in(store)
                    .insert(ObjectType::ContactCard, &contact.graph_id, id)?;
                Upserted::Created.count(&mut staged);
            }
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
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/graph/contacts/tests.rs"]
mod tests;
