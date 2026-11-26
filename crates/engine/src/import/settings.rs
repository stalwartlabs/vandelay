/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use super::Upserted;
use crate::archive::ids::settings::SettingsIds;
use crate::archive::rows::{MailRuleRecord, SieveScriptRecord, Vacation};
use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId, Store};
use crate::error::Error;
use crate::jmap::wire::identity::Identity;
use crate::jmap::wire::vacation_response::VacationResponse;
use crate::logging::{Initial, Logger, Phase};
use crate::net::http::RetryStats;
use crate::rules::MailRuleRow;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::{PlanCounts, RunOptions, RunOutcome, SummaryType, TypeCounts};
use crate::types::ObjectType;

#[derive(Debug, Clone, PartialEq)]
pub struct Keyed<T> {
    pub origin: Box<str>,
    pub row: T,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SieveScriptRow {
    pub name: String,
    pub is_active: bool,
    pub content: Vec<u8>,
}

pub struct SettingsImport {
    pub url: String,
    pub account_id: String,
    pub source_change: SourceChange,
    pub identities: Option<Vec<Keyed<Identity>>>,
    pub vacation: Option<VacationResponse>,
    pub rules: Option<Vec<Keyed<MailRuleRow>>>,
    pub sieve: Option<Vec<Keyed<SieveScriptRow>>>,
}

impl SettingsImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        match Archive::open(&options.archive) {
            Ok(archive) => self.run_on(archive, options),
            Err(error) => RunOutcome::failed(error.into()),
        }
    }

    pub fn run_on(self, archive: Archive, options: RunOptions) -> RunOutcome {
        let key = SourceKey {
            kind: SourceKind::Settings,
            url: &self.url,
            account_id: &self.account_id,
        };
        let label = SourceLabel {
            name: None,
            username: &self.account_id,
        };
        let mut run = match ImportRun::start_on(archive, options, &key, label, self.source_change) {
            Ok(run) => run,
            Err(error) => return RunOutcome::failed(error),
        };
        match self.import(&mut run) {
            Ok(()) => run.finish(RetryStats::default(), GcFailure::Warn),
            Err(error) => run.abort(error, RetryStats::default()),
        }
    }

    fn import(&self, run: &mut ImportRun) -> Result<(), Error> {
        let logger = run.options().logger.clone();
        if let Some(list) = &self.identities {
            run.settle_list(&logger, list)?;
        }
        if let Some(list) = &self.rules {
            run.settle_list(&logger, list)?;
        }
        if let Some(list) = &self.sieve {
            run.settle_list(&logger, list)?;
        }
        if let Some(found) = &self.vacation
            && let SourceClaim::Registered(source) = *run.claim()
        {
            run.checkpoint()?;
            let ty = SummaryType::VacationResponse;
            logger.info(format_args!("Importing the vacation response"));
            logger.phase(ty, Phase::Enumerating);
            let found = Some(found).filter(|v| !v.is_unset());
            let result = run.store().vacation().reconcile(source, found);
            run.summary().settle_counts(&logger, ty, result)?;
        }
        Ok(())
    }
}

impl ImportRun {
    fn settle_list<T: SettingsRow>(
        &mut self,
        logger: &Logger,
        list: &[Keyed<T>],
    ) -> Result<(), Error> {
        self.checkpoint()?;
        let ty = T::TYPE;
        logger.info(format_args!("Importing {}", Initial::Lower(ty.label())));
        logger.phase(ty.into(), Phase::Enumerating);
        let result = match *self.claim() {
            SourceClaim::DryRun(found) => {
                let plan = Writer::plan(self.store(), found, logger, list);
                plan.map(|plan| {
                    *self.summary().plan(ty) = plan;
                    TypeCounts::default()
                })
            }
            SourceClaim::Registered(source) => Writer {
                store: self.store(),
                source,
                logger,
            }
            .reconcile(list),
        };
        self.summary().settle_counts(logger, ty.into(), result)
    }
}

impl Vacation<'_> {
    pub(crate) fn reconcile(
        &self,
        source: SourceId,
        found: Option<&VacationResponse>,
    ) -> Result<TypeCounts, Error> {
        let stored = self.load().map_err(Error::partial)?;
        let mut counts = TypeCounts::default();
        match found {
            Some(found) => {
                let record = found.record();
                self.store(source, &record).map_err(Error::partial)?;
                match stored {
                    Some(s) if s.matches(&record) => Upserted::Unchanged,
                    Some(_) => Upserted::Changed,
                    None => Upserted::Created,
                }
                .count(&mut counts);
            }
            None => {
                counts.deleted = self.clear(source).map_err(Error::partial)? as u64;
            }
        }
        Ok(counts)
    }
}

struct Written<'r, T> {
    row: &'r T,
    local: LocalId,
    upserted: Upserted,
}

trait SettingsRow: Sized {
    const TYPE: ObjectType;

    fn insert(&self, store: Store<'_>) -> Result<LocalId, Error>;

    fn update(&self, store: Store<'_>, local: LocalId) -> Result<Upserted, Error>;

    fn before(_store: Store<'_>, _present: &[(&Self, LocalId)]) -> Result<(), Error> {
        Ok(())
    }

    fn after(
        _store: Store<'_>,
        _written: &[Written<'_, Self>],
        _counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        Ok(())
    }
}

impl SettingsRow for Identity {
    const TYPE: ObjectType = ObjectType::Identity;

    fn insert(&self, store: Store<'_>) -> Result<LocalId, Error> {
        Identity::insert(self, store).map_err(Error::partial)
    }

    fn update(&self, store: Store<'_>, local: LocalId) -> Result<Upserted, Error> {
        Identity::update(self, store, local)
            .map(Upserted::from)
            .map_err(Error::partial)
    }
}

impl SettingsRow for MailRuleRow {
    const TYPE: ObjectType = ObjectType::MailRule;

    fn insert(&self, store: Store<'_>) -> Result<LocalId, Error> {
        let rule = serde_json::to_string(&self.rule).map_err(Error::partial)?;
        store
            .mail_rules()
            .insert(&MailRuleRecord {
                position: self.position,
                name: &self.name,
                rule: &rule,
            })
            .map_err(Error::partial)
    }

    fn update(&self, store: Store<'_>, local: LocalId) -> Result<Upserted, Error> {
        let rule = serde_json::to_string(&self.rule).map_err(Error::partial)?;
        store
            .mail_rules()
            .update(
                local,
                &MailRuleRecord {
                    position: self.position,
                    name: &self.name,
                    rule: &rule,
                },
            )
            .map(Upserted::from)
            .map_err(Error::partial)
    }
}

impl SettingsRow for SieveScriptRow {
    const TYPE: ObjectType = ObjectType::SieveScript;

    fn insert(&self, store: Store<'_>) -> Result<LocalId, Error> {
        let blob = store
            .blobs()
            .intern(&self.content)
            .map_err(Error::partial)?;
        store
            .sieve_scripts()
            .insert(&SieveScriptRecord {
                name: Some(&self.name),
                is_active: false,
                blob,
            })
            .map_err(Error::partial)
    }

    fn update(&self, store: Store<'_>, local: LocalId) -> Result<Upserted, Error> {
        let blob = store
            .blobs()
            .intern(&self.content)
            .map_err(Error::partial)?;
        store
            .sieve_scripts()
            .update_content(local, &self.name, blob)
            .map(Upserted::from)
            .map_err(Error::partial)
    }

    fn before(store: Store<'_>, present: &[(&Self, LocalId)]) -> Result<(), Error> {
        let scripts = store.sieve_scripts();
        for (row, local) in present {
            scripts.release_name(*local, Some(&row.name))?;
        }
        Ok(())
    }

    fn after(
        store: Store<'_>,
        written: &[Written<'_, Self>],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let scripts = store.sieve_scripts();
        let desired = written.iter().find(|w| w.row.is_active).map(|w| w.local);
        let current = scripts.active()?;
        let present = |local: LocalId| written.iter().any(|w| w.local == local);
        if desired == current || (desired.is_none() && !current.is_some_and(present)) {
            return Ok(());
        }
        scripts.set_active(desired)?;
        let counted = |local: Option<LocalId>| {
            local.is_some_and(|local| {
                written
                    .iter()
                    .any(|w| w.local == local && w.upserted != Upserted::Unchanged)
            })
        };
        if !counted(desired) && !counted(current) {
            counts.updated += 1;
        }
        Ok(())
    }
}

struct Writer<'a> {
    store: Store<'a>,
    source: SourceId,
    logger: &'a Logger,
}

impl Writer<'_> {
    fn plan<T: SettingsRow>(
        store: Store<'_>,
        found: Option<SourceId>,
        logger: &Logger,
        list: &[Keyed<T>],
    ) -> Result<PlanCounts, Error> {
        let known = match found {
            Some(source) => store.settings_ids(source).all(T::TYPE)?,
            None => HashMap::new(),
        };
        let accepted = Accepted::of(list, logger);
        let present = accepted
            .rows
            .iter()
            .filter(|k| known.contains_key(&*k.origin))
            .count() as u64;
        let vanished = if accepted.is_complete() {
            known.len() as u64 - present
        } else {
            0
        };
        Ok(PlanCounts {
            new: accepted.rows.len() as u64 - present,
            vanished,
            present,
        })
    }

    fn reconcile<T: SettingsRow>(&self, list: &[Keyed<T>]) -> Result<TypeCounts, Error> {
        let ty = T::TYPE;
        let known = self.store.settings_ids(self.source).all(ty)?;
        let accepted = Accepted::of(list, self.logger);
        let vanished: Vec<(&str, LocalId)> = if accepted.is_complete() {
            known
                .iter()
                .filter(|(key, _)| !accepted.keys.contains(key.as_str()))
                .map(|(key, local)| (key.as_str(), *local))
                .collect()
        } else {
            Vec::new()
        };
        let present: Vec<(&T, LocalId)> = accepted
            .rows
            .iter()
            .filter_map(|k| known.get(&*k.origin).map(|&local| (&k.row, local)))
            .collect();

        let mut counts = TypeCounts::default();
        let tx = self.store.begin()?;
        let store = tx.store();
        let ids = store.settings_ids(self.source);
        let delete = format!("DELETE FROM {} WHERE id = ?1", ty.table());
        for (key, local) in &vanished {
            store.connection().execute(&delete, [*local])?;
            ids.delete(ty, key)?;
            counts.deleted += 1;
        }
        T::before(store, &present)?;
        let mut written = Vec::with_capacity(accepted.rows.len());
        for keyed in &accepted.rows {
            let existing = known.get(&*keyed.origin).copied();
            match Writer::write(store, ids, keyed, existing) {
                Ok((local, upserted)) => {
                    upserted.count(&mut counts);
                    written.push(Written {
                        row: &keyed.row,
                        local,
                        upserted,
                    });
                }
                Err(e) if e.aborts_run() => return Err(e),
                Err(e) => {
                    self.logger.warn(format_args!(
                        "{} {} could not be stored, so this run keeps no {} change: {e}",
                        ty.noun(),
                        keyed.origin,
                        ty.noun()
                    ));
                    return Ok(TypeCounts {
                        failed: accepted.refused + 1,
                        ..TypeCounts::default()
                    });
                }
            }
        }
        if accepted.is_complete() {
            T::after(store, &written, &mut counts)?;
        }
        tx.commit()?;
        counts.failed += accepted.refused;
        Ok(counts)
    }

    fn write<T: SettingsRow>(
        store: Store<'_>,
        ids: SettingsIds<'_>,
        keyed: &Keyed<T>,
        existing: Option<LocalId>,
    ) -> Result<(LocalId, Upserted), Error> {
        match existing {
            Some(local) => keyed.row.update(store, local).map(|u| (local, u)),
            None => {
                let local = keyed.row.insert(store)?;
                ids.insert(T::TYPE, &keyed.origin, local)?;
                Ok((local, Upserted::Created))
            }
        }
    }
}

struct Accepted<'r, T> {
    rows: Vec<&'r Keyed<T>>,
    keys: HashSet<&'r str>,
    refused: u64,
}

impl<'r, T: SettingsRow> Accepted<'r, T> {
    fn of(list: &'r [Keyed<T>], logger: &Logger) -> Accepted<'r, T> {
        let noun = T::TYPE.noun();
        let mut accepted = Accepted {
            rows: Vec::with_capacity(list.len()),
            keys: HashSet::with_capacity(list.len()),
            refused: 0,
        };
        for keyed in list {
            if keyed.origin.is_empty() {
                accepted.refused += 1;
                logger.warn(format_args!(
                    "{noun} without a source key cannot be imported; nothing vanished is removed"
                ));
            } else if !accepted.keys.insert(&keyed.origin) {
                accepted.refused += 1;
                logger.warn(format_args!(
                    "{noun} {} repeats a source key and cannot be imported; nothing vanished is removed",
                    keyed.origin
                ));
            } else {
                accepted.rows.push(keyed);
            }
        }
        accepted
    }

    fn is_complete(&self) -> bool {
        self.refused == 0
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/import/settings/tests.rs"]
mod tests;
