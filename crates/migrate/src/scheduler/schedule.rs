/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::Transaction;
use time::{Duration, OffsetDateTime};

use super::action::Target;
use super::store::{Account, Origin, Store, time};
use crate::jobs::{AccountId, Requester, TaskId};
use crate::plan::{CutoverPlan, DeltaSchedule};
use crate::project::ProjectError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Schedules {
    deltas: Option<Duration>,
    catch_up: Option<Duration>,
}

fn every(schedule: DeltaSchedule) -> Option<Duration> {
    match schedule {
        DeltaSchedule::Manual => None,
        DeltaSchedule::Every(span) => Duration::try_from(span.duration()).ok(),
    }
}

const OPEN_ACCOUNTS: &str = "SELECT id, last_delta_at FROM accounts \
     WHERE last_delta_at IS NOT NULL OR state IN ('ready', 'synced', 'switched', 'verified') \
     OR id IN (SELECT account_id FROM tasks WHERE status = 'queued' AND requester = 'schedule')";

impl Schedules {
    pub fn of(cutover: &CutoverPlan) -> Schedules {
        Schedules {
            deltas: every(cutover.deltas),
            catch_up: every(cutover.catch_up),
        }
    }

    pub const fn any(self) -> bool {
        self.deltas.is_some() || self.catch_up.is_some()
    }

    pub fn seed(
        self,
        tx: &Transaction<'_>,
        account: &Account,
        from: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<Option<TaskId>, ProjectError> {
        let every = if account.boundary.crossed() {
            self.catch_up
        } else {
            self.deltas
        };
        let Some(not_before) = every.and_then(|every| from.checked_add(every)) else {
            return Ok(None);
        };
        match Target::delta(account.mode, account.state, account.boundary) {
            Some(Target::Account(kind)) if account.admits(kind) => {
                if Store(tx).queued_kind(account.id, kind)? {
                    return Ok(None);
                }
                Store(tx)
                    .enqueue(
                        Some(account.id),
                        kind,
                        Origin::of(kind, Requester::Schedule),
                        not_before,
                        now,
                    )
                    .map(Some)
            }
            Some(Target::Account(_) | Target::Project(_)) | None => Ok(None),
        }
    }

    pub fn entered(
        self,
        tx: &Transaction<'_>,
        account: &Account,
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        if account.state.seeds_on_entry() {
            self.seed(tx, account, at, at)?;
        }
        Ok(())
    }

    pub fn reseed(self, tx: &Transaction<'_>, now: OffsetDateTime) -> Result<usize, ProjectError> {
        let open = self.open_accounts(tx, now)?;
        Store(tx).cancel_scheduled()?;
        self.seed_all(tx, open, now)
    }

    pub fn seed_open(
        self,
        tx: &Transaction<'_>,
        now: OffsetDateTime,
    ) -> Result<usize, ProjectError> {
        let open = self.open_accounts(tx, now)?;
        self.seed_all(tx, open, now)
    }

    fn open_accounts(
        self,
        tx: &Transaction<'_>,
        now: OffsetDateTime,
    ) -> Result<Vec<(AccountId, OffsetDateTime)>, ProjectError> {
        let mut open = Vec::new();
        if !self.any() {
            return Ok(open);
        }
        let mut select = tx.prepare_cached(OPEN_ACCOUNTS)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let last = match row.get::<_, Option<i64>>(1)? {
                Some(seconds) => time(seconds)?,
                None => now,
            };
            open.push((AccountId::new(row.get(0)?), last));
        }
        Ok(open)
    }

    fn seed_all(
        self,
        tx: &Transaction<'_>,
        open: Vec<(AccountId, OffsetDateTime)>,
        now: OffsetDateTime,
    ) -> Result<usize, ProjectError> {
        let mut seeded = 0;
        for (id, last) in open {
            if let Some(account) = Account::load(tx, id)?
                && self.seed(tx, &account, last, now)?.is_some()
            {
                seeded += 1;
            }
        }
        Ok(seeded)
    }
}

pub(super) fn delta_done(
    tx: &Transaction<'_>,
    account: AccountId,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    tx.prepare_cached("UPDATE accounts SET last_delta_at = ?2 WHERE id = ?1")?
        .execute((account.get(), at.unix_timestamp()))?;
    Ok(())
}
