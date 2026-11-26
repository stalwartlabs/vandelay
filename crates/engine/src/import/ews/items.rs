/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use crate::archive::ids::ews::ItemRow;
use crate::archive::{LocalId, Store};
use crate::error::Error;
use crate::exchange::ews::EwsClient;
use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::parse::{
    FindItemResponse, ResponseMessage, SyncChange, SyncFolderItemsResponse,
};
use crate::exchange::ews::types::{FolderId, ItemId};
use crate::exchange::ews::xml::{EwsRequest, FolderRef, ItemShape, Traversal};
use crate::import::Enumerated;
use crate::logging::Counted;
use crate::sync::RunOptions;
use crate::sync::pool::Pool;

use super::folder_sync::ItemKind;

pub const MAX_EWS_CONNECTIONS: usize = 8;
const FIND_ITEM_PAGE_SIZE: u32 = 500;
pub(super) const MAX_FIND_ITEM_OFFSET: u32 = 1_000_000;
const MAX_SYNC_ROUNDS: u32 = 200;
const GET_ITEM_RESPONSE: &str = "GetItemResponseMessage";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemEnumeration {
    SyncFolderItems,
    FindItem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncBatch(u32);

impl SyncBatch {
    pub const MAX: SyncBatch = SyncBatch(512);
    const MIN: SyncBatch = SyncBatch(32);

    pub fn new(changes: u32) -> SyncBatch {
        SyncBatch(changes.clamp(SyncBatch::MIN.0, SyncBatch::MAX.0))
    }

    pub fn get(self) -> u32 {
        self.0
    }

    pub fn shrink(self) -> SyncBatch {
        SyncBatch((self.0 / 2).max(SyncBatch::MIN.0))
    }
}

pub struct ItemRunCtx<'a> {
    pub client: &'a EwsClient,
    pub url: &'a str,
    pub owner_smtp: Option<&'a str>,
    pub batch_size: usize,
    pub attachment_batch: usize,
    pub connections: usize,
    pub enumeration: ItemEnumeration,
    pub sync_batch: SyncBatch,
    pub options: &'a RunOptions,
}

#[derive(Debug, Clone)]
pub struct EnumeratedItem {
    pub element: String,
    pub id: ItemId,
    pub item_class: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EnumerationOutcome {
    pub items: Vec<EnumeratedItem>,
    pub mode: EnumerationMode,
}

#[derive(Debug, Clone)]
pub enum EnumerationMode {
    Full {
        listing: Enumerated,
    },
    Repeated,
    Delta {
        deletions: Vec<String>,
        new_sync_state: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct DiffPlan {
    pub new: Vec<ItemId>,
    pub vanished: Vec<(String, LocalId)>,
    pub present_changed: Vec<(ItemId, LocalId)>,
    pub present_unchanged: usize,
}

struct FetchedBatch {
    len: usize,
    result: Result<Vec<ResponseMessage>, EwsError>,
}

pub struct GetItemBatchOutcome {
    pub messages: Vec<ResponseMessage>,
    pub failed_items: u64,
}

impl ItemRunCtx<'_> {
    fn batch(&self) -> usize {
        self.batch_size.max(1)
    }

    fn workers(&self) -> usize {
        self.connections.clamp(1, MAX_EWS_CONNECTIONS)
    }

    pub fn enumerate(
        &self,
        folder: &FolderId,
        prior_sync_state: Option<&str>,
    ) -> Result<EnumerationOutcome, EwsError> {
        if self.enumeration == ItemEnumeration::SyncFolderItems
            && let Some(state) = prior_sync_state
            && !state.is_empty()
            && let Some(outcome) = self.sync_folder_items(folder, state)?
        {
            return Ok(outcome);
        }
        self.find_items(folder)
    }

    fn sync_folder_items(
        &self,
        folder: &FolderId,
        prior_state: &str,
    ) -> Result<Option<EnumerationOutcome>, EwsError> {
        let mut sync_state = prior_state.to_owned();
        let mut items = Vec::new();
        let mut deletions = Vec::new();
        let mut rounds = 0;
        let mut batch = self.sync_batch;
        let version = self.client.server_version();
        loop {
            let retries_before = self.client.stats().retries_observed;
            let body = EwsRequest::SyncFolderItems {
                folder,
                sync_state: &sync_state,
                max_changes: batch.get(),
                version,
            };
            let resp = match self.client.call(self.url, &body) {
                Ok(r) => r,
                Err(EwsError::SoapFault { code, .. }) if code.restarts_full_sync() => {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            let parsed = SyncFolderItemsResponse::parse(&resp.body)?;
            for change in parsed.changes {
                match change {
                    SyncChange::Create {
                        id,
                        element,
                        item_class,
                    }
                    | SyncChange::Update {
                        id,
                        element,
                        item_class,
                    } => items.push(EnumeratedItem {
                        element,
                        id,
                        item_class,
                    }),
                    SyncChange::Delete { id } => deletions.push(id.id),
                    SyncChange::ReadFlagChange { id, .. } => items.push(EnumeratedItem {
                        element: "Message".to_owned(),
                        id,
                        item_class: None,
                    }),
                }
            }
            if self.client.stats().retries_observed > retries_before {
                let shrunk = batch.shrink();
                if shrunk != batch {
                    self.options.logger.warn(format_args!(
                        "SyncFolderItems throttled; shrinking the change batch from {} to {}",
                        batch.get(),
                        shrunk.get()
                    ));
                    batch = shrunk;
                }
            }
            sync_state = parsed.sync_state;
            if !parsed.more {
                break;
            }
            rounds += 1;
            if rounds > MAX_SYNC_ROUNDS {
                break;
            }
        }
        Ok(Some(EnumerationOutcome {
            items,
            mode: EnumerationMode::Delta {
                deletions,
                new_sync_state: sync_state,
            },
        }))
    }

    fn find_items(&self, folder: &FolderId) -> Result<EnumerationOutcome, EwsError> {
        let mut items: Vec<EnumeratedItem> = Vec::new();
        let mut previous_len = 0;
        let mut offset: u32 = 0;
        let mode = loop {
            let body = EwsRequest::FindItem {
                parent: FolderRef::Concrete(folder),
                traversal: Traversal::Shallow,
                offset,
                page_size: FIND_ITEM_PAGE_SIZE,
            };
            let resp = self.client.call(self.url, &body)?;
            let parsed = FindItemResponse::parse(&resp.body)?;
            let repeated = previous_len > 0
                && parsed.items.len() == previous_len
                && parsed
                    .items
                    .iter()
                    .rev()
                    .zip(items.iter().rev())
                    .all(|(entry, held)| entry.id.id == held.id.id);
            if repeated {
                break EnumerationMode::Repeated;
            }
            previous_len = parsed.items.len();
            let returned = u32::try_from(previous_len).unwrap_or(u32::MAX);
            items.extend(parsed.items.into_iter().map(|entry| EnumeratedItem {
                element: entry.element,
                id: entry.id,
                item_class: entry.item_class,
            }));
            if !parsed.more {
                break EnumerationMode::Full {
                    listing: Enumerated::Complete,
                };
            }
            offset = offset.saturating_add(returned);
            if returned == 0 || offset > MAX_FIND_ITEM_OFFSET {
                break EnumerationMode::Full {
                    listing: Enumerated::Partial,
                };
            }
        };
        Ok(EnumerationOutcome { items, mode })
    }

    pub fn get_items(
        &self,
        shape: ItemShape,
        ids: &[ItemId],
    ) -> Result<GetItemBatchOutcome, EwsError> {
        let batch = self.batch();
        let workers = self.workers();
        let version = self.client.server_version();
        let mut failed_items: u64 = 0;
        let mut messages = Vec::new();
        if workers <= 1 || ids.len() <= batch {
            for chunk in ids.chunks(batch) {
                if !self.client.cancel().is_running() {
                    break;
                }
                let body = EwsRequest::GetItem {
                    shape,
                    ids: chunk,
                    version,
                };
                let parsed = self
                    .client
                    .call(self.url, &body)
                    .map_err(|e| (e, "GetItem batch failed"))
                    .and_then(|resp| {
                        ResponseMessage::parse_all(&resp.body, GET_ITEM_RESPONSE)
                            .map_err(|e| (e, "GetItem batch parse failed"))
                    });
                match parsed {
                    Ok(mut msgs) => {
                        failed_items += self.unanswered(chunk.len(), msgs.len());
                        messages.append(&mut msgs);
                    }
                    Err((EwsError::Cancelled(_), _)) => break,
                    Err((e, what)) if e.is_per_batch() => {
                        self.options.logger.warn(format_args!(
                            "{what} ({e}); {} left for the next run",
                            Counted::new(chunk.len() as u64, "item", "items")
                        ));
                        failed_items += chunk.len() as u64;
                    }
                    Err((e, _)) => return Err(e),
                }
            }
            return Ok(GetItemBatchOutcome {
                messages,
                failed_items,
            });
        }
        let client = self.client.clone();
        let url = self.url.to_owned();
        let pool: Pool<Vec<ItemId>, FetchedBatch> =
            Pool::new(workers, self.client.cancel(), move |chunk: Vec<ItemId>| {
                let body = EwsRequest::GetItem {
                    shape,
                    ids: &chunk,
                    version,
                };
                FetchedBatch {
                    len: chunk.len(),
                    result: client
                        .call(&url, &body)
                        .and_then(|resp| ResponseMessage::parse_all(&resp.body, GET_ITEM_RESPONSE)),
                }
            });
        let mut submitted = 0usize;
        for chunk in ids.chunks(batch) {
            pool.submit(chunk.to_vec());
            submitted += 1;
        }
        let mut abort = None;
        for _ in 0..submitted {
            let Ok(FetchedBatch { len: n, result }) = pool.recv() else {
                break;
            };
            match result {
                Ok(mut msgs) => {
                    failed_items += self.unanswered(n, msgs.len());
                    messages.append(&mut msgs);
                }
                Err(EwsError::Cancelled(_)) => {}
                Err(e) if e.is_per_batch() => {
                    self.options.logger.warn(format_args!(
                        "GetItem batch failed ({e}); {} left for the next run",
                        Counted::new(n as u64, "item", "items")
                    ));
                    failed_items += n as u64;
                }
                Err(e) => {
                    abort.get_or_insert(e);
                }
            }
        }
        match abort {
            Some(e) => Err(e),
            None => Ok(GetItemBatchOutcome {
                messages,
                failed_items,
            }),
        }
    }

    fn unanswered(&self, asked: usize, answered: usize) -> u64 {
        let missing = asked.saturating_sub(answered) as u64;
        if missing > 0 {
            self.options.logger.warn(format_args!(
                "GetItem answered {answered} of {asked} ids; {} left for the next run",
                Counted::new(missing, "item", "items")
            ));
        }
        missing
    }

    pub fn for_each_fetched_item(
        &self,
        store: Store<'_>,
        kind: ItemKind,
        ids: &[ItemId],
        failed_items: &mut u64,
        mut on_message: impl FnMut(ResponseMessage) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let batch = self.batch();
        let window = batch.saturating_mul(self.workers()).max(batch);
        for win in ids.chunks(window) {
            let outcome = self.get_items(kind.shape(), win)?;
            *failed_items = failed_items.saturating_add(outcome.failed_items);
            if self.client.cancel().is_running() {
                let bytes = outcome
                    .messages
                    .iter()
                    .map(|msg| msg.inner_xml.len() as u64)
                    .sum();
                self.options
                    .logger
                    .progress_add(kind.item().into(), win.len() as u64, bytes);
            }
            for msg in outcome.messages {
                if let Err(e) = on_message(msg) {
                    if e.aborts_run() {
                        return Err(e);
                    }
                    self.options
                        .logger
                        .warn(format_args!("EWS item not imported: {e}"));
                    *failed_items = failed_items.saturating_add(1);
                }
            }
            self.options.checkpoint(store.connection())?;
        }
        Ok(())
    }
}

impl EnumerationOutcome {
    pub fn plan(&self, local: &[ItemRow]) -> DiffPlan {
        match &self.mode {
            EnumerationMode::Full { .. } | EnumerationMode::Repeated => {
                DiffPlan::full(&self.items, local)
            }
            EnumerationMode::Delta { deletions, .. } => {
                DiffPlan::delta(&self.items, deletions, local)
            }
        }
    }
}

impl DiffPlan {
    fn delta(changes: &[EnumeratedItem], deletions: &[String], local: &[ItemRow]) -> DiffPlan {
        let local: HashMap<&str, &ItemRow> =
            local.iter().map(|r| (r.item_id.as_str(), r)).collect();
        let mut plan = DiffPlan::default();
        for s in changes {
            match local.get(s.id.id.as_str()) {
                None => plan.new.push(s.id.clone()),
                Some(row) => plan.present_changed.push((s.id.clone(), row.local_id)),
            }
        }
        plan.vanished.extend(
            deletions
                .iter()
                .filter_map(|d| local.get(d.as_str()).map(|row| (d.clone(), row.local_id))),
        );
        plan
    }

    pub fn full(server: &[EnumeratedItem], local: &[ItemRow]) -> DiffPlan {
        let by_id: HashMap<&str, &ItemRow> =
            local.iter().map(|r| (r.item_id.as_str(), r)).collect();
        let mut on_server = HashSet::with_capacity(server.len());
        let mut plan = DiffPlan::default();
        for s in server {
            on_server.insert(s.id.id.as_str());
            match by_id.get(s.id.id.as_str()) {
                None => plan.new.push(s.id.clone()),
                Some(row) if s.id.change_key.is_empty() || s.id.change_key == row.change_key => {
                    plan.present_unchanged += 1;
                }
                Some(row) => plan.present_changed.push((s.id.clone(), row.local_id)),
            }
        }
        plan.vanished.extend(
            local
                .iter()
                .filter(|row| !on_server.contains(row.item_id.as_str()))
                .map(|row| (row.item_id.clone(), row.local_id)),
        );
        plan
    }

    pub fn into_fetch(self) -> (Vec<ItemId>, HashMap<String, LocalId>) {
        let mut to_fetch = self.new;
        let mut existing = HashMap::with_capacity(self.present_changed.len());
        to_fetch.reserve(self.present_changed.len());
        for (id, local) in self.present_changed {
            existing.insert(id.id.clone(), local);
            to_fetch.push(id);
        }
        (to_fetch, existing)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/ews/items/tests.rs"]
mod tests;
