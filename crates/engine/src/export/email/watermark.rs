/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;

use super::{Create, Failure};
use crate::archive::LocalId;
use crate::archive::state::export::{ExportState, RetryKind};
use crate::error::Error;
use crate::types::ObjectType;

pub(super) struct Floors(Vec<LocalId>);

impl Floors {
    pub(super) fn new(creates: &[Create<'_>], top: LocalId) -> Floors {
        let mut floors = Vec::with_capacity(creates.len() + 1);
        let mut floor = top.get().saturating_add(1);
        floors.push(LocalId::from_raw(floor));
        for create in creates.iter().rev() {
            floor = floor.min(create.group.lowest().get());
            floors.push(LocalId::from_raw(floor));
        }
        floors.reverse();
        Floors(floors)
    }

    pub(super) fn mark_after(&self, done: usize) -> LocalId {
        let floor = self.0.get(done).or(self.0.last()).map_or(0, |f| f.get());
        LocalId::from_raw(floor.saturating_sub(1))
    }
}

pub(super) struct Settled {
    pub(super) failed: HashSet<LocalId>,
    retried: HashSet<LocalId>,
}

impl Settled {
    pub(super) fn new(state: ExportState<'_>) -> Result<Settled, Error> {
        let retried = state
            .retries(ObjectType::Email)
            .map_err(Error::partial)?
            .into_iter()
            .filter(|retry| retry.kind == RetryKind::Create)
            .map(|retry| retry.local)
            .collect();
        Ok(Settled {
            failed: HashSet::new(),
            retried,
        })
    }

    pub(super) fn record(
        &mut self,
        state: ExportState<'_>,
        chunk: &[Create<'_>],
        failures: &mut Vec<Failure>,
        now: &str,
    ) -> Result<(), Error> {
        let ty = ObjectType::Email;
        for failure in failures.drain(..) {
            let Some(create) = chunk.iter().find(|c| c.group.lead() == failure.lead) else {
                continue;
            };
            for member in create.group.members() {
                state
                    .record_failure(ty, member, RetryKind::Create, &failure.error)
                    .map_err(Error::partial)?;
                self.failed.insert(member);
            }
            state
                .clear_refusal(ty, failure.lead)
                .map_err(Error::partial)?;
        }
        if !self.retried.is_empty() {
            for member in chunk.iter().flat_map(|c| c.group.members()) {
                if !self.failed.contains(&member) && self.retried.remove(&member) {
                    state.clear_retry(ty, member).map_err(Error::partial)?;
                }
            }
        }
        state.confirm_chunk(ty, now).map_err(Error::partial)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/export/email/watermark/tests.rs"]
mod tests;
