/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde_json::{Map, Value, json};

use super::Exporter;
use super::mark::{Failures, ItemError, SET_TOO_LARGE};
use super::uploader::Uploader;
use crate::archive::LocalId;
use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::jmap::request::{SetOutcome, SetRequest};
use crate::jmap::wire::JmapId;
use crate::logging::Initial;
use crate::sync::TypeCounts;
use crate::sync::jmap_map::LocalIds;
use crate::types::ObjectType;

#[derive(Default)]
pub(super) struct Maps {
    targets: HashMap<ObjectType, HashMap<LocalId, JmapId>>,
    absent: HashSet<(ObjectType, LocalId)>,
}

impl Maps {
    pub(super) fn insert(&mut self, ty: ObjectType, local: LocalId, target: JmapId) {
        self.targets.entry(ty).or_default().insert(local, target);
    }

    pub(super) fn mark_absent(&mut self, ty: ObjectType, local: LocalId) {
        self.absent.insert((ty, local));
    }

    pub(super) fn is_absent(&self, ty: ObjectType, local: LocalId) -> bool {
        self.absent.contains(&(ty, local))
    }

    pub(super) fn drop_absent(
        &self,
        ty: ObjectType,
        ids: &mut LocalIds,
    ) -> Result<usize, ItemError> {
        let mut absent = None;
        for &local in ids.as_slice() {
            if self.get(ty, local).is_some() {
                continue;
            }
            if !self.is_absent(ty, local) {
                return Ok(0);
            }
            absent.get_or_insert(local);
        }
        let Some(first) = absent else {
            return Ok(0);
        };
        let before = ids.as_slice().len();
        ids.retain(|&local| self.get(ty, local).is_some());
        match ids.as_slice().len() {
            0 => Err(ItemError::Absent(ty, first)),
            kept => Ok(before - kept),
        }
    }

    pub(super) fn target(&self, ty: ObjectType, local: LocalId) -> Option<JmapId> {
        self.get(ty, local).cloned()
    }

    pub(super) fn get(&self, ty: ObjectType, local: LocalId) -> Option<&JmapId> {
        self.targets.get(&ty)?.get(&local)
    }

    pub(super) fn targets(&self, ty: ObjectType) -> impl Iterator<Item = &JmapId> {
        self.targets.get(&ty).into_iter().flat_map(HashMap::values)
    }

    pub(super) fn record_created(
        &mut self,
        ty: ObjectType,
        outcome: &SetOutcome,
        counts: &mut TypeCounts,
    ) {
        for (cid, v) in &outcome.created {
            if let Some(local) = ClientId::parse(cid)
                && let Some(id) = TargetJson(v).id()
            {
                self.insert(ty, local, JmapId(id.to_owned()));
                counts.created += 1;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClientId(String);

impl ClientId {
    pub(super) fn object(local: LocalId) -> ClientId {
        ClientId(format!("c{local}"))
    }

    pub(super) fn email(local: LocalId) -> ClientId {
        ClientId(format!("e{local}"))
    }

    pub(super) fn parse(cid: &str) -> Option<LocalId> {
        cid.strip_prefix('c')?
            .parse::<i64>()
            .ok()
            .map(LocalId::from_raw)
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    pub(super) fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for ClientId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy)]
pub(super) struct TargetJson<'v>(pub(super) &'v Value);

impl<'v> TargetJson<'v> {
    pub(super) fn id(self) -> Option<&'v str> {
        self.text("id")
    }

    pub(super) fn text(self, key: &str) -> Option<&'v str> {
        self.0.get(key)?.as_str()
    }

    pub(super) fn flag(self, key: &str) -> Option<bool> {
        self.0.get(key)?.as_bool()
    }

    pub(super) fn may_delete(self) -> Option<bool> {
        self.0.get("myRights")?.get("mayDelete")?.as_bool()
    }

    pub(super) fn error_type(self) -> Option<&'v str> {
        self.text("type")
    }

    pub(super) fn existing_id(self) -> Option<&'v str> {
        if self.error_type() == Some("alreadyExists") {
            self.text("existingId")
        } else {
            None
        }
    }
}

impl Exporter<'_> {
    pub(super) fn query_get(
        &self,
        ty: ObjectType,
        props: Option<&[&str]>,
    ) -> Result<Vec<Value>, Error> {
        self.query_get_filtered(ty, props, None)
    }

    pub(super) fn query_get_filtered(
        &self,
        ty: ObjectType,
        props: Option<&[&str]>,
        filter: Option<&Value>,
    ) -> Result<Vec<Value>, Error> {
        let ids = self
            .account
            .query_all_ids_filtered(ty.jmap_name(), filter)?;
        let list = if ids.is_empty() {
            Vec::new()
        } else {
            self.account.get::<Value>(ty.jmap_name(), &ids, props)?.list
        };
        if let Some(collector) = self.collector
            && filter.is_none()
        {
            collector.listed(ty, list.len());
        }
        Ok(list)
    }

    pub(super) fn get_all(&self, ty: ObjectType) -> Result<Vec<Value>, JmapError> {
        let list = self.account.get_all::<Value>(ty.jmap_name())?.list;
        if let Some(collector) = self.collector {
            collector.listed(ty, list.len());
        }
        Ok(list)
    }

    pub(super) fn set(
        &self,
        type_name: &str,
        request: SetRequest<'_>,
    ) -> Result<SetOutcome, JmapError> {
        self.account.set(
            type_name,
            SetRequest {
                cancel: Some(&self.options.cancel),
                ..request
            },
        )
    }

    pub(super) fn create(
        &self,
        ty: ObjectType,
        creates: Vec<(ClientId, Value)>,
    ) -> Result<SetOutcome, Error> {
        Ok(self.try_create(ty, creates)?)
    }

    pub(super) fn try_create(
        &self,
        ty: ObjectType,
        creates: Vec<(ClientId, Value)>,
    ) -> Result<SetOutcome, JmapError> {
        if self.is_dry_run() {
            let mut outcome = SetOutcome::default();
            outcome.created.reserve(creates.len());
            for (cid, _) in creates {
                if let Some(collector) = self.collector
                    && let Some(local) = ClientId::parse(cid.as_str())
                {
                    collector.unmatched(ty, local);
                }
                let synthetic = json!({ "id": format!("dryrun-{}-{cid}", ty.jmap_name()) });
                outcome.created.push((cid.into_string(), synthetic));
            }
            return Ok(outcome);
        }
        let map: Map<String, Value> = creates
            .into_iter()
            .map(|(cid, obj)| (cid.into_string(), obj))
            .collect();
        let outcome = self.set(
            ty.jmap_name(),
            SetRequest {
                create: Some(Value::Object(map)),
                ..Default::default()
            },
        )?;
        let created: Vec<LocalId> = outcome
            .created
            .iter()
            .filter_map(|(cid, _)| ClientId::parse(cid))
            .collect();
        if let Err(e) = self
            .store
            .export_state(self.target)
            .clear_refusals(ty, &created)
        {
            self.options.logger.warn(format_args!(
                "clearing recorded refusals of created {} failed: {e}",
                Initial::Lower(ty.label())
            ));
        }
        Ok(outcome)
    }

    pub(super) fn retry_if_blob_missing<E: From<Error>>(
        &self,
        ty: ObjectType,
        cid: &ClientId,
        uploader: &mut Uploader<'_>,
        outcome: SetOutcome,
        mut rebuild: impl FnMut(&mut Uploader<'_>) -> Result<Value, E>,
    ) -> Result<SetOutcome, E> {
        let blob_missing = outcome.not_created.iter().any(|(c, err)| {
            c == cid.as_str() && TargetJson(err).error_type() == Some("blobNotFound")
        });
        if !blob_missing {
            return Ok(outcome);
        }
        uploader.invalidate_touched();
        let wire = rebuild(uploader)?;
        uploader.clear_touched();
        Ok(self.create(ty, vec![(cid.clone(), wire)])?)
    }

    pub(super) fn warn_not_created(
        &self,
        ty: ObjectType,
        cid: &str,
        err: &Value,
        counts: &mut TypeCounts,
        failures: &mut Failures,
    ) {
        self.options
            .logger
            .warn(format_args!("{} {cid} not created: {err}", ty.noun()));
        match ClientId::parse(cid) {
            Some(local) if TargetJson(err).error_type() == Some(SET_TOO_LARGE) => {
                failures.refuse(counts, local, err)
            }
            Some(local) => failures.fail(counts, local, err),
            _ => counts.failed += 1,
        }
    }
}
