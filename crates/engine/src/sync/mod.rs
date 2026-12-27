/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod calcard;
pub mod cancel;
pub mod dates;
pub mod diff;
pub mod emailmeta;
pub(crate) mod jmap_map;
pub mod keys;
pub mod keywords;
pub mod pool;
pub mod run;
pub mod tree;
pub mod vanish;
pub mod zones;

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::archive::Archive;
use crate::error::Error;
#[cfg(vandelay_tests)]
use crate::failpoint::Failpoints;
use crate::inspect::InspectTap;
use crate::logging::{Initial, Logger, Phase};
use crate::net::budget::Budget;
use crate::net::http::{ClientOptions, RetryStats, TlsPolicy};
use crate::net::retry::RetryPolicy;
use crate::types::ObjectType;

use self::cancel::Cancel;

pub const SUMMARY_TYPES: usize = ObjectType::ALL.len() + 1;

pub struct RunOptions {
    pub archive: PathBuf,
    pub threads: usize,
    pub mode: RunMode,
    pub max_retries: u32,
    pub tls: TlsPolicy,
    pub logger: Logger,
    pub cancel: Cancel,
    pub budget: Budget,
    pub inspect: Option<InspectTap>,
    #[cfg(vandelay_tests)]
    pub failpoints: Failpoints,
}

impl RunOptions {
    pub fn new(archive: PathBuf, logger: Logger) -> RunOptions {
        RunOptions {
            archive,
            threads: 1,
            mode: RunMode::Apply,
            max_retries: 0,
            tls: TlsPolicy::Verify,
            logger,
            cancel: Cancel::default(),
            budget: Budget::default(),
            inspect: None,
            #[cfg(vandelay_tests)]
            failpoints: Failpoints::default(),
        }
    }

    pub fn client_options(&self) -> ClientOptions {
        ClientOptions {
            retry: RetryPolicy::new(self.max_retries),
            tls: self.tls.clone(),
            logger: self.logger.clone(),
            budget: self.budget.clone(),
            cancel: self.cancel.clone(),
        }
    }

    pub fn checkpoint(&self, conn: &Connection) -> Result<(), Error> {
        self.serve_tap(conn);
        self.cancel.check()
    }

    pub fn serve_tap(&self, conn: &Connection) {
        if let Some(tap) = &self.inspect
            && conn.is_autocommit()
        {
            tap.serve(conn, &self.archive);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Apply,
    DryRun,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeCounts {
    pub created: u64,
    pub fetched: u64,
    pub updated: u64,
    pub deleted: u64,
    pub skipped: u64,
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub late_old: u64,
}

const _: () = assert!(usize::BITS <= u64::BITS);

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl TypeCounts {
    pub fn add(&mut self, other: &TypeCounts) {
        self.created += other.created;
        self.fetched += other.fetched;
        self.updated += other.updated;
        self.deleted += other.deleted;
        self.skipped += other.skipped;
        self.failed += other.failed;
        self.late_old += other.late_old;
    }

    pub(crate) fn committed<T, E>(
        &mut self,
        op: impl FnOnce(&mut TypeCounts) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut staged = TypeCounts::default();
        let out = op(&mut staged)?;
        self.add(&staged);
        Ok(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SummaryType {
    Object(ObjectType),
    VacationResponse,
}

impl SummaryType {
    pub const fn label(self) -> &'static str {
        match self {
            SummaryType::Object(ty) => ty.label(),
            SummaryType::VacationResponse => "Vacation response",
        }
    }

    pub const fn noun(self) -> &'static str {
        match self {
            SummaryType::Object(ty) => ty.noun(),
            SummaryType::VacationResponse => "vacation response",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            SummaryType::Object(ty) => ty.index(),
            SummaryType::VacationResponse => ObjectType::ALL.len(),
        }
    }
}

impl From<ObjectType> for SummaryType {
    fn from(ty: ObjectType) -> SummaryType {
        SummaryType::Object(ty)
    }
}

impl PartialEq<ObjectType> for SummaryType {
    fn eq(&self, other: &ObjectType) -> bool {
        *self == SummaryType::Object(*other)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanCounts {
    pub new: u64,
    pub vanished: u64,
    pub present: u64,
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub per_type: Vec<(SummaryType, TypeCounts)>,
    pub plan: Vec<(SummaryType, PlanCounts)>,
    pub retries_observed: u64,
    pub retry_after_sleeps: u64,
    pub archived: Vec<(ObjectType, u64)>,
    pub named_roles: Vec<(Box<str>, &'static str)>,
    pub not_copied: Vec<NotCopied>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotCopied {
    pub detail: Box<str>,
    pub refused: Option<SummaryType>,
}

impl NotCopied {
    pub fn note(detail: impl Into<Box<str>>) -> NotCopied {
        NotCopied {
            detail: detail.into(),
            refused: None,
        }
    }

    pub fn refused(ty: impl Into<SummaryType>, detail: impl Into<Box<str>>) -> NotCopied {
        NotCopied {
            detail: detail.into(),
            refused: Some(ty.into()),
        }
    }
}

impl Summary {
    pub fn counts(&mut self, ty: impl Into<SummaryType>) -> &mut TypeCounts {
        Summary::slot(&mut self.per_type, ty.into())
    }

    pub fn get(&self, ty: impl Into<SummaryType>) -> Option<&TypeCounts> {
        let ty = ty.into();
        self.per_type
            .iter()
            .find_map(|(t, counts)| (*t == ty).then_some(counts))
    }

    pub fn plan(&mut self, ty: impl Into<SummaryType>) -> &mut PlanCounts {
        Summary::slot(&mut self.plan, ty.into())
    }

    fn slot<T: Default>(rows: &mut Vec<(SummaryType, T)>, ty: SummaryType) -> &mut T {
        let index = rows.iter().position(|(t, _)| *t == ty);
        let (_, value) = match index {
            Some(index) => &mut rows[index],
            None => rows.push_mut((ty, T::default())),
        };
        value
    }

    pub fn absorb(&mut self, other: Summary) {
        for (ty, counts) in other.per_type {
            self.counts(ty).add(&counts);
        }
        for (ty, counts) in other.plan {
            let slot = self.plan(ty);
            slot.new += counts.new;
            slot.vanished += counts.vanished;
            slot.present += counts.present;
        }
        self.retries_observed += other.retries_observed;
        self.retry_after_sleeps += other.retry_after_sleeps;
        for (ty, count) in other.archived {
            match self.archived.iter_mut().find(|(t, _)| *t == ty) {
                Some((_, slot)) => *slot = count,
                None => self.archived.push((ty, count)),
            }
        }
        self.named_roles.extend(other.named_roles);
        self.not_copied.extend(other.not_copied);
    }

    pub fn refused(&self) -> impl Iterator<Item = SummaryType> + '_ {
        self.not_copied.iter().filter_map(|n| n.refused)
    }

    pub fn set_retry_stats(&mut self, stats: RetryStats) {
        self.retries_observed = stats.retries_observed;
        self.retry_after_sleeps = stats.retry_after_sleeps;
    }

    pub fn any_failed(&self) -> bool {
        self.per_type.iter().any(|(_, c)| c.failed > 0)
    }

    pub fn failed(&self) -> u64 {
        self.per_type.iter().map(|(_, c)| c.failed).sum()
    }

    pub(crate) fn record(
        &mut self,
        logger: &Logger,
        ty: impl Into<SummaryType>,
        counts: TypeCounts,
    ) {
        let ty = ty.into();
        logger.counts(ty, &counts);
        logger.phase(ty, Phase::Done);
        *self.counts(ty) = counts;
    }

    pub(crate) fn report_all(&self, logger: &Logger) {
        for (ty, counts) in &self.per_type {
            logger.counts(*ty, counts);
            logger.phase(*ty, Phase::Done);
        }
    }

    pub(crate) fn settle(
        &mut self,
        logger: &Logger,
        ty: SummaryType,
        result: Result<(), Error>,
        counts: Option<TypeCounts>,
    ) -> Result<(), Error> {
        let counts = match (result, counts) {
            (Ok(()), counts) => counts.unwrap_or_default(),
            (Err(Error::Cancelled), Some(counts)) => {
                self.record(logger, ty, counts);
                return Err(Error::Cancelled);
            }
            (Err(e), _) if e.aborts_run() => return Err(e),
            (Err(e), counts) => {
                logger.warn(format_args!(
                    "{} aborted: {e}; continuing, the run will exit 5",
                    Initial::Lower(ty.label())
                ));
                let mut counts = counts.unwrap_or_default();
                counts.failed += 1;
                counts
            }
        };
        self.record(logger, ty, counts);
        Ok(())
    }

    pub(crate) fn settle_counts(
        &mut self,
        logger: &Logger,
        ty: SummaryType,
        result: Result<TypeCounts, Error>,
    ) -> Result<(), Error> {
        match result {
            Ok(counts) => self.settle(logger, ty, Ok(()), Some(counts)),
            Err(e) => self.settle(logger, ty, Err(e), None),
        }
    }

    pub(crate) fn count_archived(&mut self, path: &Path, logger: &Logger) {
        let Summary {
            per_type, archived, ..
        } = self;
        let mut types = per_type
            .iter()
            .filter_map(|(ty, _)| match ty {
                SummaryType::Object(ty) => Some(*ty),
                SummaryType::VacationResponse => None,
            })
            .peekable();
        if types.peek().is_none() {
            return;
        }
        let archive = match Archive::open_read_only(path) {
            Ok(archive) => archive,
            Err(e) => {
                logger.warn(format_args!("counting archived items failed: {e}"));
                return;
            }
        };
        let store = archive.store();
        for ty in types {
            match store.count(ty) {
                Ok(count) => archived.push((ty, count)),
                Err(e) => logger.warn(format_args!(
                    "counting archived {} failed: {e}",
                    Initial::Lower(ty.label())
                )),
            }
        }
    }
}

#[derive(Debug)]
pub struct RunOutcome {
    pub summary: Summary,
    pub error: Option<Error>,
}

impl RunOutcome {
    pub fn failed(error: Error) -> RunOutcome {
        RunOutcome {
            summary: Summary::default(),
            error: Some(error),
        }
    }

    pub fn into_result(self) -> Result<Summary, Error> {
        match self.error {
            Some(error) => Err(error),
            None => Ok(self.summary),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/tests.rs"]
mod tests;
