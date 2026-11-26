/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::slice;

use rusqlite::{Connection, Transaction};
use time::OffsetDateTime;

use super::binding::{Identities, follow_mode};
use super::lock::ProjectLock;
use super::{ProjectDir, ProjectError};
use crate::flow::ops::finished_at;
use crate::jobs::JobState;
use crate::plan::{AccountOverride, CutoverMode, Plan, PlanFingerprint, Scope};
use crate::scheduler::{Refusals, retarget};
use crate::secrets::{Unlock, Vault, VaultFile};
use crate::state::{Meta, StateStore};

const PROXIED: &str = "SELECT p.address, a.state, a.boundary_at IS NOT NULL, p.login_forms \
     FROM accounts a JOIN principals p ON p.id = a.principal \
     WHERE a.mode = ?1 ORDER BY p.address, a.id";

#[derive(Debug)]
pub struct Draft<'a> {
    pub plan: &'a mut Plan,
    pub state: &'a Transaction<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSaved<R> {
    pub value: R,
    pub fingerprint: PlanFingerprint,
    pub warnings: Box<[Box<str>]>,
}

impl ProjectDir {
    pub fn create_project(&self, scope: Scope) -> Result<Meta, ProjectError> {
        self.create()?;
        let _lock = ProjectLock::acquire(self)?;
        let plan = self.plan();
        if plan.exists() {
            return Err(ProjectError::AlreadyProject { path: plan });
        }
        let store = StateStore::create(&self.state(), scope)?;
        Plan::new(scope).save(&plan)?;
        Ok(store.meta().clone())
    }

    pub fn load_plan(&self) -> Result<(Plan, PlanFingerprint), ProjectError> {
        let (_, meta) = StateStore::open_read_only(&self.state())?;
        Plan::load(&self.plan(), meta.scope)
    }

    pub fn finished(&self) -> Result<bool, ProjectError> {
        let (conn, _) = StateStore::open_read_only(&self.state())?;
        Ok(finished_at(&conn, OffsetDateTime::now_utc())?.is_some())
    }

    pub fn prepare_vault<E: From<ProjectError>>(
        &self,
        unlock: impl FnOnce(VaultFile) -> Result<Unlock, E>,
    ) -> Result<Unlock, E> {
        let _lock = ProjectLock::acquire(self)?;
        let path = self.vault();
        if path.try_exists().map_err(ProjectError::io(&path))? {
            return unlock(VaultFile::Present);
        }
        let (conn, meta) = StateStore::open_read_only(&self.state())?;
        if finished_at(&conn, OffsetDateTime::now_utc())?.is_some() {
            return Err(ProjectError::Finished.into());
        }
        let unlock = unlock(VaultFile::Missing)?;
        Vault::create(&path, &meta.project_id, &unlock)?;
        Ok(unlock)
    }

    pub fn edit_draft<R>(
        &self,
        edit: impl FnOnce(Draft<'_>) -> Result<R, ProjectError>,
    ) -> Result<DraftSaved<R>, ProjectError> {
        let _lock = ProjectLock::acquire(self)?;
        let path = self.plan();
        let mut store = StateStore::open(&self.state())?;
        let scope = store.meta().scope;
        let (mut plan, fingerprint) = Plan::load(&path, scope)?;
        let original = plan.clone();
        let tx = store.transaction()?;
        let value = edit(Draft {
            plan: &mut plan,
            state: &tx,
        })?;
        plan.scope.matches_project(scope)?;
        plan.validate().map_err(ProjectError::PlanInvalid)?;
        if plan == original {
            tx.commit()?;
            return Ok(DraftSaved {
                value,
                fingerprint,
                warnings: Box::default(),
            });
        }
        Identities::of(&plan).check_edit(&Identities::of(&original), &Identities::bound(&tx)?)?;
        follow_mode(&tx, plan.cutover.mode)?;
        let refused = retarget(&tx, &plan, Refusals::ChangedSince(&original))?.refused;
        let unmapped = unmapped_login_forms(&tx, &original, &plan)?;
        let selected =
            plan.select_saved_csv(&tx, &original, self.root(), OffsetDateTime::now_utc())?;
        let (staged, fingerprint) = plan.stage(&path)?;
        tx.commit()?;
        staged.install()?;
        Ok(DraftSaved {
            value,
            fingerprint,
            warnings: refused
                .into_iter()
                .map(|loss| loss.detail)
                .chain(unmapped)
                .chain(selected.warning())
                .chain(plan.warnings().map(Box::from))
                .collect(),
        })
    }
}

pub(crate) fn unmapped_login_forms(
    conn: &Connection,
    before: &Plan,
    after: &Plan,
) -> Result<Vec<Box<str>>, ProjectError> {
    let old = before.forms_overrides();
    let new = after.forms_overrides();
    let changed: HashSet<&str> = old
        .keys()
        .chain(new.keys())
        .copied()
        .filter(|address| {
            old.get(address).map(|entry| &entry.login_forms)
                != new.get(address).map(|entry| &entry.login_forms)
        })
        .collect();
    let mut warnings = Vec::new();
    if changed.is_empty() {
        return Ok(warnings);
    }
    let mut accounts = conn.prepare_cached(PROXIED)?;
    let mut rows = accounts.query([CutoverMode::Proxy.as_str()])?;
    while let Some(row) = rows.next()? {
        let text = |index| row.get_ref(index)?.as_str().map_err(rusqlite::Error::from);
        let Some(&address) = changed.get(text(0)?) else {
            continue;
        };
        let state = JobState::parse(text(1)?).map_err(|_| ProjectError::StateMalformed {
            what: "accounts.state",
        })?;
        let switched: bool = row.get(2)?;
        let unmapped = match (state, switched) {
            (_, true) => Unmapped::Switched,
            (JobState::Switching { .. }, false) => Unmapped::Switching,
            (_, false) => continue,
        };
        let discovered = text(3)?;
        let forms = |entry: Option<&&AccountOverride>| {
            let overrides = entry.map_or(&[][..], |entry| slice::from_ref(*entry));
            AccountOverride::effective_login_forms(overrides, address, || {
                serde_json::from_str(discovered).map_err(|_| ProjectError::StateMalformed {
                    what: "principals.login_forms",
                })
            })
        };
        let mapped = forms(old.get(address))?;
        let gained = forms(new.get(address))?
            .iter()
            .any(|form| !mapped.contains(form));
        if gained {
            warnings.push(unmapped.warning(address));
        }
    }
    Ok(warnings)
}

impl Plan {
    fn forms_overrides(&self) -> HashMap<&str, &AccountOverride> {
        self.accounts
            .iter()
            .filter(|entry| !entry.login_forms.is_empty())
            .map(|entry| (entry.address.as_str(), entry))
            .collect()
    }
}

#[derive(Debug, Clone, Copy)]
enum Unmapped {
    Switched,
    Switching,
}

impl Unmapped {
    fn warning(self, address: &str) -> Box<str> {
        match self {
            Unmapped::Switched => format!(
                "{address} has already switched: the added login forms keep reaching the source; map them on the proxy to the new destination"
            ),
            Unmapped::Switching => format!(
                "{address} is switching: an attempt that is already running does not map the added login forms; if it completes, map them on the proxy to the new destination"
            ),
        }
        .into_boxed_str()
    }
}
