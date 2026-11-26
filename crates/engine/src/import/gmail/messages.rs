/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::mem;

use crate::archive::rows::EmailRecord;
use crate::error::Error;
use crate::gmail::GmailError;
use crate::gmail::api::RawMessage;
use crate::import::Upserted;
use crate::sync::TypeCounts;
use crate::sync::dates::Rfc3339;
use crate::sync::emailmeta::EmailMeta;
use crate::sync::pool::{Pool, Weight};
use crate::types::ObjectType;

use super::coordinator::{CHUNK_SIZE, GmailCoordinator, Listing, NewMessage};

const WINDOW_PER_WORKER: usize = 2;
const MILLIS_PER_SECOND: u64 = 1000;

struct Fetched {
    raw: RawMessage,
    meta: EmailMeta,
}

type Downloaded = (usize, Result<Fetched, GmailError>);

fn weight(downloaded: &Downloaded) -> Weight {
    Weight::of(
        1,
        downloaded
            .1
            .as_ref()
            .map_or(0, |fetched| fetched.raw.bytes.len()),
    )
}

impl GmailCoordinator<'_> {
    pub fn fetch(
        &self,
        listing: &Listing,
        wanted: &[NewMessage],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let api = self.api.clone();
        let pool: Pool<(usize, Box<str>), Downloaded> = Pool::new(
            self.workers,
            self.api.client().cancel(),
            move |(at, id): (usize, Box<str>)| {
                let fetched = api.raw(&id).map(|raw| Fetched {
                    meta: EmailMeta::from_blob(&raw.bytes),
                    raw,
                });
                (at, fetched)
            },
        )
        .metered(&self.options.logger, ObjectType::Email.into(), weight);
        let mut jobs = wanted
            .iter()
            .enumerate()
            .filter_map(|(at, message)| listing.ids.get(message.at).map(|id| (at, id.clone())));
        let mut in_flight = 0usize;
        for job in jobs.by_ref().take(self.workers * WINDOW_PER_WORKER) {
            pool.submit(job);
            in_flight += 1;
        }
        let mut stop: Option<GmailError> = None;
        let mut batch = None;
        let mut staged = TypeCounts::default();
        let mut in_batch = 0usize;
        while in_flight > 0 {
            let Ok((at, result)) = pool.recv() else {
                break;
            };
            in_flight -= 1;
            if stop.is_none()
                && let Some(job) = jobs.next()
            {
                pool.submit(job);
                in_flight += 1;
            }
            let Some((message, id)) = wanted
                .get(at)
                .and_then(|message| Some((message, listing.ids.get(message.at)?)))
            else {
                continue;
            };
            let fetched = match result {
                Ok(fetched) => fetched,
                Err(err) if err.stops_fetch() => {
                    stop.get_or_insert(err);
                    continue;
                }
                Err(GmailError::NotFound) => {
                    counts.skipped += 1;
                    continue;
                }
                Err(err) => {
                    counts.failed += 1;
                    self.options
                        .logger
                        .warn(format_args!("email {id} fetch failed: {err}"));
                    continue;
                }
            };
            let tx = match batch.take() {
                Some(tx) => tx,
                None => self.store.begin()?,
            };
            let store = tx.store();
            let internal = fetched
                .raw
                .internal_date_ms
                .and_then(|ms| u64::try_from(ms).ok())
                .map(|ms| Rfc3339::from_unix(ms / MILLIS_PER_SECOND));
            let received_at = match internal {
                Some(at) => at,
                None => {
                    let (at, from) = match fetched.meta.date.as_deref().and_then(Rfc3339::normalise)
                    {
                        Some(date) => (date, "its Date header"),
                        None => (Rfc3339::EPOCH.to_owned(), "the epoch"),
                    };
                    self.options.logger.warn(format_args!(
                        "email {id} has no usable internalDate; using {from} as the received date"
                    ));
                    at
                }
            };
            let message_match = fetched.meta.index.to_json();
            let local = store.emails().insert(&EmailRecord {
                blob: store.blobs().intern(&fetched.raw.bytes)?,
                received_at: &received_at,
                mailboxes: &message.mailboxes,
                keywords: &message.keywords,
                message_match: Some(&message_match),
            })?;
            self.ids_in(store).insert(ObjectType::Email, id, local)?;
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
        if let Some(err) = stop {
            return Err(err.into());
        }
        self.options.cancel.check()?;
        Ok(())
    }
}
