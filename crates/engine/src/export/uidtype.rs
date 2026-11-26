/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt;

use rusqlite::params;
use serde::Deserialize;
use serde_json::Value;

use super::mark::{CANDIDATE, Failures, ItemError};
use super::prune::{DestroyOrder, TargetObj};
use super::target::{ClientId, Maps, TargetJson};
use super::uploader::Uploader;
use super::{Exporter, Plan};
use crate::archive::LocalId;
use crate::error::Error;
use crate::jmap::wire::JmapId;
use crate::jmap::wire::calendar_event::CalendarEvent;
use crate::jmap::wire::contact_card::ContactCard;
use crate::sync::TypeCounts;
use crate::sync::jmap_map::LocalIds;
use crate::types::ObjectType;

#[derive(Default, Deserialize)]
struct EventKey {
    uid: Option<Value>,
    #[serde(rename = "@type")]
    kind: Option<Value>,
}

struct UidLocals {
    rows: Vec<(LocalId, String)>,
    prunes: bool,
}

struct ItemLabel<'u> {
    ty: ObjectType,
    local: LocalId,
    uid: &'u str,
}

impl fmt::Display for ItemLabel<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} local {}", self.ty.jmap_name(), self.local)?;
        if !self.uid.is_empty() {
            write!(f, " (uid {})", self.uid)?;
        }
        Ok(())
    }
}

impl Exporter<'_> {
    pub(super) fn reconcile_uid_type(
        &self,
        ty: ObjectType,
        maps: &mut Maps,
        counts: &mut TypeCounts,
    ) -> Result<Plan, Error> {
        let UidLocals { rows, prunes } = self.uid_locals(ty)?;
        if rows.is_empty() && self.export_mode.is_create_only() {
            return Ok(Plan::default());
        }
        let targets = self.query_get(ty, None)?;
        let mut by_uid: HashMap<&str, &str> = HashMap::with_capacity(targets.len());
        for t in &targets {
            let t = TargetJson(t);
            if let (Some(uid), Some(id)) = (t.text("uid"), t.id()) {
                by_uid.entry(uid).or_insert(id);
            }
        }

        let mut matched_uids: HashSet<&str> = HashSet::new();
        let uploader = Uploader::new(self);
        let mut failures = Failures::default();
        for (local, uid) in &rows {
            let label = ItemLabel {
                ty,
                local: *local,
                uid,
            };
            if let Some((target_uid, tid)) = by_uid.get_key_value(uid.as_str()) {
                maps.insert(ty, *local, JmapId((*tid).to_owned()));
                matched_uids.insert(target_uid);
                counts.skipped += 1;
                continue;
            }
            let wire = match self.uid_create(&label, maps, &uploader) {
                Ok(w) => w,
                Err(ItemError::Failed(e)) if e.aborts_run() => return Err(e),
                Err(e) => {
                    self.options
                        .logger
                        .warn(format_args!("{label} skipped: {e}"));
                    failures.item(counts, *local, &e);
                    continue;
                }
            };
            let created = self
                .try_create(ty, vec![(ClientId::object(*local), wire)])
                .map_err(ItemError::from);
            let outcome = match created {
                Ok(o) => o,
                Err(ItemError::Failed(e)) if e.aborts_run() => return Err(e),
                Err(e) => {
                    self.options
                        .logger
                        .warn(format_args!("{label} not created: {e}"));
                    failures.item(counts, *local, &e);
                    continue;
                }
            };
            maps.record_created(ty, &outcome, counts);
            for (cid, err) in &outcome.not_created {
                self.warn_not_created(ty, cid, err, counts, &mut failures);
            }
        }
        if let Some((top, _)) = rows.last() {
            self.settle(ty, *top, &failures)?;
        }
        if !prunes {
            return Ok(Plan::default());
        }

        let objs: Vec<TargetObj<'_>> = targets
            .iter()
            .filter_map(|t| {
                let t = TargetJson(t);
                Some(TargetObj {
                    id: t.id()?,
                    matched: t.text("uid").is_some_and(|u| matched_uids.contains(u)),
                    protected: false,
                    may_delete: ty == ObjectType::ContactCard
                        || CalendarEvent::is_event(t.0.get("@type")),
                    parent: None,
                })
            })
            .collect();
        Ok(Plan::prune(TargetObj::candidates(
            &objs,
            DestroyOrder::ById,
        )))
    }

    fn uid_locals(&self, ty: ObjectType) -> Result<UidLocals, Error> {
        let candidates = self.candidates(ty)?;
        let sql = if ty == ObjectType::ContactCard {
            format!("{} WHERE {CANDIDATE} ORDER BY id", ContactCard::SELECT)
        } else {
            format!("{} AND {CANDIDATE} ORDER BY id", CalendarEvent::SELECT)
        };
        let mut stmt = self
            .store
            .connection()
            .prepare(&sql)
            .map_err(Error::partial)?;
        let mut prunes = ty == ObjectType::ContactCard;
        let rows = stmt
            .query_map(self.candidate_params(ty, candidates), |r| {
                let uid = if ty == ObjectType::ContactCard {
                    r.get::<_, String>(1)?
                } else {
                    let data = r.get_ref(4)?.as_str()?;
                    let key: EventKey = serde_json::from_str(data).unwrap_or_default();
                    prunes |= CalendarEvent::is_event(key.kind.as_ref());
                    match key.uid {
                        Some(Value::String(uid)) => uid,
                        _ => String::new(),
                    }
                };
                Ok((r.get(0)?, uid))
            })
            .and_then(Iterator::collect)
            .map_err(Error::partial)?;
        Ok(UidLocals { rows, prunes })
    }

    fn uid_create(
        &self,
        label: &ItemLabel<'_>,
        maps: &Maps,
        uploader: &Uploader<'_>,
    ) -> Result<Value, ItemError> {
        let (ty, local) = (label.ty, label.local);
        let conn = self.store.connection();
        let resolve = |ty, id| maps.target(ty, id);
        let bytes = |blob| uploader.bytes(blob);
        if ty == ObjectType::ContactCard {
            let (uid, books, data): (String, String, String) = conn
                .query_row(
                    &format!("{} WHERE id = ?1", ContactCard::SELECT),
                    params![local],
                    |r| Ok((r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(Error::partial)?;
            let mut books = LocalIds::parse(&books)?;
            let dropped = maps.drop_absent(ObjectType::AddressBook, &mut books)?;
            self.warn_dropped(label, ObjectType::AddressBook, dropped);
            return Ok(ContactCard::export_json(
                &uid, &books, &data, &resolve, &bytes,
            )?);
        }
        let (calendars, is_draft, use_default_alerts, data): (String, i64, i64, String) = conn
            .query_row(
                &format!("{} AND id = ?1", CalendarEvent::SELECT),
                params![local],
                |r| Ok((r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(Error::partial)?;
        let mut calendars = LocalIds::parse(&calendars)?;
        let dropped = maps.drop_absent(ObjectType::Calendar, &mut calendars)?;
        self.warn_dropped(label, ObjectType::Calendar, dropped);
        Ok(CalendarEvent::export_json(
            &calendars,
            is_draft != 0,
            use_default_alerts != 0,
            &data,
            &resolve,
            &bytes,
        )?)
    }

    fn warn_dropped(&self, label: &ItemLabel<'_>, container: ObjectType, dropped: usize) {
        if dropped > 0 {
            self.options.logger.warn(format_args!(
                "{label}: {dropped} {}(s) not on the target and not recreated in create-only mode; filed in the remaining ones",
                container.noun()
            ));
        }
    }
}
