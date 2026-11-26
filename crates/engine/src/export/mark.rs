/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fmt::{self, Display};

use super::Exporter;
use crate::archive::LocalId;
use crate::archive::state::export::{RefusalReason, RetryKind};
use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::sync::TypeCounts;
use crate::sync::dates::Rfc3339;
use crate::types::ObjectType;

pub(super) const CANDIDATE: &str = "(id > ?1 OR id IN (
    SELECT local_id FROM export_retry
    WHERE target_url = ?2 AND account_id = ?3 AND type_name = ?4 AND kind = 'create'
    UNION ALL
    SELECT local_id FROM export_refused
    WHERE target_url = ?2 AND account_id = ?3 AND type_name = ?4 AND reason = 'archiveDefect'))";

#[derive(Clone, Copy)]
pub(super) struct Candidates {
    pub(super) since: LocalId,
    pub(super) pending_to: Option<LocalId>,
}

pub(super) const SET_TOO_LARGE: &str = "tooLarge";

pub(super) enum ItemError {
    Failed(Error),
    OverSize(JmapError),
    Absent(ObjectType, LocalId),
}

impl From<Error> for ItemError {
    fn from(e: Error) -> ItemError {
        ItemError::Failed(e)
    }
}

impl From<JmapError> for ItemError {
    fn from(e: JmapError) -> ItemError {
        if e.is_over_size() {
            ItemError::OverSize(e)
        } else {
            ItemError::Failed(Error::from(e))
        }
    }
}

impl fmt::Display for ItemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ItemError::Failed(e) => e.fmt(f),
            ItemError::OverSize(e) => write!(
                f,
                "{e}; exceeds the target server size limit, so it is skipped and re-running will not migrate it"
            ),
            ItemError::Absent(ty, local) => write!(
                f,
                "its {} local {local} is not on the target and is not recreated in create-only mode",
                ty.noun()
            ),
        }
    }
}

#[derive(Default)]
pub(super) struct Failures(Vec<(LocalId, String)>, Vec<(LocalId, String)>);

impl Failures {
    pub(super) fn refuse(&mut self, counts: &mut TypeCounts, local: LocalId, detail: impl Display) {
        counts.skipped += 1;
        self.1.push((local, detail.to_string()));
    }

    pub(super) fn fail(&mut self, counts: &mut TypeCounts, local: LocalId, error: impl Display) {
        counts.failed += 1;
        self.0.push((local, error.to_string()));
    }

    pub(super) fn item(&mut self, counts: &mut TypeCounts, local: LocalId, error: &ItemError) {
        match error {
            ItemError::Failed(e) => self.fail(counts, local, e),
            ItemError::OverSize(e) => self.refuse(counts, local, e),
            ItemError::Absent(..) => self.fail(counts, local, error),
        }
    }
}

impl Exporter<'_> {
    pub(super) fn candidates(&self, ty: ObjectType) -> Result<Candidates, Error> {
        if !self.export_mode.is_create_only() {
            return Ok(Candidates {
                since: LocalId::from_raw(0),
                pending_to: None,
            });
        }
        self.drop_vanished_retries(ty)?;
        let mark = self
            .store
            .export_state(self.target)
            .mark(ty)
            .map_err(Error::partial)?;
        Ok(Candidates {
            since: mark.map_or(LocalId::from_raw(0), |m| m.last_id),
            pending_to: mark.and_then(|m| m.pending_to),
        })
    }

    pub(super) fn candidate_params(
        &self,
        ty: ObjectType,
        candidates: Candidates,
    ) -> (LocalId, &str, &str, &'static str) {
        (
            candidates.since,
            self.target.url(),
            self.target.account_id(),
            ty.jmap_name(),
        )
    }

    pub(super) fn settle(
        &self,
        ty: ObjectType,
        top: LocalId,
        failures: &Failures,
    ) -> Result<(), Error> {
        let keeps_marks = self.export_mode.is_create_only();
        if self.is_dry_run() {
            if let Some(collector) = self.collector {
                for (local, _) in &failures.0 {
                    collector.failed(ty, *local);
                }
                for (local, _) in &failures.1 {
                    collector.unmatched(ty, *local);
                }
            }
            return Ok(());
        }
        let now = Rfc3339::now();
        let tx = self.store.begin().map_err(Error::partial)?;
        let state = tx.store().export_state(self.target);
        state.drop_vanished_refusals(ty).map_err(Error::partial)?;
        for (local, detail) in &failures.1 {
            state
                .record_refusal(ty, *local, RefusalReason::OverSize, detail)
                .map_err(Error::partial)?;
        }
        let failed: Vec<LocalId> = failures.0.iter().map(|(local, _)| *local).collect();
        state.clear_refusals(ty, &failed).map_err(Error::partial)?;
        if !keeps_marks && !failures.0.is_empty() {
            return tx.commit().map_err(Error::partial);
        }
        for (local, error) in &failures.0 {
            state
                .record_failure(ty, *local, RetryKind::Create, error)
                .map_err(Error::partial)?;
        }
        let failed: HashSet<LocalId> = failed.into_iter().collect();
        state
            .close_mark(ty, top, &failed, &now)
            .map_err(Error::partial)?;
        tx.commit().map_err(Error::partial)
    }

    pub(super) fn sweep_refusals(&self, ty: ObjectType) -> Result<(), Error> {
        if self.is_dry_run() {
            return Ok(());
        }
        self.store
            .export_state(self.target)
            .drop_vanished_refusals(ty)
            .map_err(Error::partial)?;
        Ok(())
    }

    pub(super) fn refused(&self, ty: ObjectType) -> Result<HashSet<LocalId>, Error> {
        self.sweep_refusals(ty)?;
        let state = self.store.export_state(self.target);
        Ok(state
            .refusals(ty)
            .map_err(Error::partial)?
            .into_iter()
            .map(|r| r.local)
            .collect())
    }

    pub(super) fn refuse(
        &self,
        ty: ObjectType,
        local: LocalId,
        reason: RefusalReason,
        detail: &str,
    ) -> Result<(), Error> {
        if self.is_dry_run() {
            if let Some(collector) = self.collector {
                collector.unmatched(ty, local);
            }
            return Ok(());
        }
        self.store
            .export_state(self.target)
            .record_refusal(ty, local, reason, detail)
            .map_err(Error::partial)
    }

    pub(super) fn forget_refusal(
        &self,
        ty: ObjectType,
        local: LocalId,
        refused: &mut HashSet<LocalId>,
    ) -> Result<(), Error> {
        if self.is_dry_run() || !refused.remove(&local) {
            return Ok(());
        }
        self.store
            .export_state(self.target)
            .clear_refusal(ty, local)
            .map_err(Error::partial)
    }

    pub(super) fn item_failed(&self, ty: ObjectType, local: LocalId) -> Result<(), Error> {
        if let Some(collector) = self.collector {
            collector.failed(ty, local);
        }
        if self.is_dry_run() {
            return Ok(());
        }
        self.store
            .export_state(self.target)
            .clear_refusal(ty, local)
            .map_err(Error::partial)
    }

    fn drop_vanished_retries(&self, ty: ObjectType) -> Result<(), Error> {
        if self.is_dry_run() {
            return Ok(());
        }
        let dropped = self
            .store
            .export_state(self.target)
            .drop_vanished_retries(ty)
            .map_err(Error::partial)?;
        for retry in &dropped {
            self.options.logger.warn(format_args!(
                "{} local {} left the archive before it was exported (last error: {})",
                ty.noun(),
                retry.local,
                retry.last_error
            ));
        }
        Ok(())
    }
}
