/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::archive::rows::{AddressBookRecord, ContactCardRecord, Subscribed};
use crate::archive::{LocalId, Store};
use crate::error::Error;
use crate::gmail::GmailError;
use crate::import::Upserted;
use crate::import::graph::contacts::ImageBytes;
use crate::sync::TypeCounts;
use crate::sync::calcard::{JsContact, SyntheticUid};
use crate::types::ObjectType;

use super::OtherContacts;
use super::api::GoogleApi;
use super::coordinator::{CHUNK_SIZE, GoogleCoordinator};
use super::vcard::Card;
use super::wire::Person;

const USER_GROUP: &str = "USER_CONTACT_GROUP";
const OTHER_PREFIX: &str = "otherContacts/";
const OCTET_STREAM: &str = "application/octet-stream";
const MEDIA: &str = "media";

#[derive(Clone, Copy)]
pub struct Book {
    pub key: &'static str,
    pub name: &'static str,
    pub is_default: bool,
}

pub const CONTACTS: Book = Book {
    key: "contacts",
    name: "Contacts",
    is_default: true,
};

pub const OTHER_CONTACTS: Book = Book {
    key: "otherContacts",
    name: "Other contacts",
    is_default: false,
};

pub struct Contacts {
    pub groups: HashMap<Box<str>, Box<str>>,
    pub books: Vec<(Book, Vec<Person>)>,
    pub other: OtherContacts,
    pub other_refused: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Photos {
    pub copied: u64,
    pub failed: u64,
}

impl Contacts {
    pub fn collect(api: &GoogleApi, other: OtherContacts) -> Result<Contacts, GmailError> {
        let groups = api
            .groups()?
            .into_iter()
            .filter(|group| group.group_type.as_deref() == Some(USER_GROUP))
            .filter_map(|group| {
                let name = group.formatted_name.or(group.name)?;
                Some((group.resource_name, name))
            })
            .collect();
        let mut books = vec![(CONTACTS, api.connections()?)];
        let mut other = other;
        let mut other_refused = None;
        if other == OtherContacts::Include {
            match api.other_contacts() {
                Ok(people) => books.push((OTHER_CONTACTS, people)),
                Err(GmailError::Refused(text)) => {
                    other = OtherContacts::Exclude;
                    other_refused = Some(text);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(Contacts {
            groups,
            books,
            other,
            other_refused,
        })
    }

    pub fn left_unread(&self, key: &str) -> bool {
        self.other == OtherContacts::Exclude
            && (key == OTHER_CONTACTS.key || key.starts_with(OTHER_PREFIX))
    }

    pub fn keys(&self) -> (Vec<String>, Vec<String>) {
        let books = self
            .books
            .iter()
            .map(|(book, _)| book.key.to_owned())
            .collect();
        let cards = self
            .books
            .iter()
            .flat_map(|(_, people)| people.iter().map(|p| p.resource_name.to_string()))
            .collect();
        (books, cards)
    }
}

impl Person {
    pub fn photo_url(&self) -> Option<&str> {
        self.photos
            .iter()
            .find(|photo| !photo.default)
            .and_then(|photo| photo.url.as_deref())
    }
}

impl GoogleCoordinator<'_> {
    pub fn write_contacts(
        &self,
        listing: &Contacts,
        book_counts: &mut TypeCounts,
        card_counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let ids = self.ids();
        let known_books = ids.all(ObjectType::AddressBook)?;
        let known_cards = ids.all(ObjectType::ContactCard)?;
        let mut locals: Vec<LocalId> = Vec::with_capacity(listing.books.len());
        let tx = self.store.begin()?;
        let mut staged = TypeCounts::default();
        for (book, _) in &listing.books {
            let record = AddressBookRecord {
                name: book.name,
                description: None,
                sort_order: 0,
                is_default: book.is_default,
                subscribed: Subscribed::Yes,
            };
            let store = tx.store();
            let local = match known_books.get(book.key) {
                Some(&id) => {
                    Upserted::from(store.address_books().update(id, &record)?).count(&mut staged);
                    id
                }
                None => {
                    let id = store.address_books().insert(&record)?;
                    store
                        .google_ids(self.source)
                        .insert(ObjectType::AddressBook, book.key, id)?;
                    Upserted::Created.count(&mut staged);
                    id
                }
            };
            locals.push(local);
        }
        tx.commit()?;
        book_counts.add(&staged);

        let mut photos = Photos::default();
        let mut seen: HashSet<&str> = HashSet::with_capacity(known_cards.len());
        let mut text = String::new();
        for ((_, people), &book) in listing.books.iter().zip(&locals) {
            for chunk in people.chunks(CHUNK_SIZE) {
                let tx = self.store.begin()?;
                let mut staged = TypeCounts::default();
                for person in chunk {
                    let key = &*person.resource_name;
                    let uid = SyntheticUid::derive(key);
                    text.clear();
                    Card {
                        person,
                        uid: &uid,
                        groups: &listing.groups,
                    }
                    .render(&mut text);
                    let existing = known_cards.get(key).copied();
                    let written =
                        self.write_card(tx.store(), existing, person, &text, book, &mut photos);
                    match written {
                        Ok(upserted) => upserted.count(&mut staged),
                        Err(err) if err.aborts_run() => return Err(err),
                        Err(err) => {
                            self.options
                                .logger
                                .warn(format_args!("contact {key}: {err}"));
                            staged.failed += 1;
                        }
                    }
                    seen.insert(key);
                }
                tx.commit()?;
                card_counts.add(&staged);
                self.options.checkpoint(self.store.connection())?;
            }
        }
        if photos.failed > 0 {
            self.options.logger.warn(format_args!(
                "{} contact photo(s) could not be read and are not copied",
                photos.failed
            ));
        }

        let vanished: Vec<(String, LocalId)> = known_cards
            .into_iter()
            .filter(|(key, _)| !seen.contains(key.as_str()) && !listing.left_unread(key))
            .collect();
        self.sweep(ObjectType::ContactCard, &vanished, card_counts)?;
        let vanished: Vec<(String, LocalId)> = known_books
            .into_iter()
            .filter(|(key, _)| !listing.books.iter().any(|(book, _)| book.key == key))
            .filter(|(key, _)| !listing.left_unread(key))
            .collect();
        self.sweep(ObjectType::AddressBook, &vanished, book_counts)
    }

    fn write_card(
        &self,
        store: Store<'_>,
        existing: Option<LocalId>,
        person: &Person,
        text: &str,
        book: LocalId,
        photos: &mut Photos,
    ) -> Result<Upserted, Error> {
        let key = &*person.resource_name;
        let mut card = JsContact::from_vcard(text, key)
            .map_err(|e| Error::Partial(format!("vCard parse: {e}")))?;
        if let Some(url) = person.photo_url() {
            match self.api.photo(url) {
                Ok(bytes) if !bytes.is_empty() => {
                    let media_type = ImageBytes(&bytes).media_type().unwrap_or(OCTET_STREAM);
                    let blob = store.blobs().intern(&bytes).map_err(Error::partial)?;
                    if let Value::Object(map) = &mut card.data {
                        map.insert(
                            MEDIA.to_owned(),
                            json!({
                                "photo": {
                                    "@type": "Media",
                                    "kind": "photo",
                                    "@blob": blob.get(),
                                    "mediaType": media_type,
                                }
                            }),
                        );
                    }
                    photos.copied += 1;
                }
                Ok(_) => {}
                Err(GmailError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(err) if !err.is_permanent() => {
                    return Err(Error::Partial(format!(
                        "photo not read, the card is left as archived: {err}"
                    )));
                }
                Err(err) => {
                    self.options
                        .logger
                        .progress(format_args!("contact {key}: photo not read: {err}"));
                    photos.failed += 1;
                    let archived = match existing {
                        Some(id) => store.contact_cards().data(id).map_err(Error::partial)?,
                        None => None,
                    };
                    let media = archived
                        .and_then(|data| serde_json::from_str::<Value>(&data).ok())
                        .and_then(|mut data| data.get_mut(MEDIA).map(Value::take));
                    if let (Some(media), Value::Object(map)) = (media, &mut card.data) {
                        map.insert(MEDIA.to_owned(), media);
                    }
                }
            }
        }
        let data = card.data.to_string();
        let record = ContactCardRecord {
            uid: &card.uid,
            address_books: &[book],
            data: &data,
        };
        let cards = store.contact_cards();
        match existing {
            Some(id) => cards.update(id, &record).map(Upserted::from),
            None => cards.insert(&record).and_then(|id| {
                store
                    .google_ids(self.source)
                    .insert(ObjectType::ContactCard, key, id)
                    .map(|()| Upserted::Created)
            }),
        }
        .map_err(Error::partial)
    }
}
