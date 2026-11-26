/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension};

use crate::flow::event::{ApiEvent, ProgressView};
use crate::flow::wire::PhaseView;
use crate::jobs::{AccountId, Boundary, CutoverMode, Failure, Hold, JobState, TaskKind};
use crate::project::ProjectError;

const ACCOUNT_VIEW: &str =
    "SELECT state, hold, failure, mode, boundary_at IS NOT NULL FROM accounts WHERE id = ?1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    pub state: JobState,
    pub hold: Hold,
    pub failure: Option<Box<Failure>>,
    pub phase: Option<PhaseView>,
    pub progress: Option<ProgressView>,
    pub mode: CutoverMode,
    pub boundary: bool,
}

impl AccountView {
    pub fn read(conn: &Connection, id: AccountId) -> Result<Option<AccountView>, ProjectError> {
        let row = conn
            .prepare_cached(ACCOUNT_VIEW)?
            .query_row([id.get()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            })
            .optional()?;
        let Some((state, hold, failure, mode, boundary)) = row else {
            return Ok(None);
        };
        Ok(Some(AccountView {
            state: JobState::parse(&state).map_err(|_| ProjectError::StateMalformed {
                what: "accounts.state",
            })?,
            hold: serde_json::from_str(&hold).map_err(|_| ProjectError::StateMalformed {
                what: "accounts.hold",
            })?,
            failure: failure
                .map(|failure| serde_json::from_str(&failure))
                .transpose()
                .map_err(|_| ProjectError::StateMalformed {
                    what: "accounts.failure",
                })?,
            phase: None,
            progress: None,
            mode: mode.parse().map_err(|_| ProjectError::StateMalformed {
                what: "accounts.mode",
            })?,
            boundary,
        }))
    }

    pub const fn admits(&self, kind: TaskKind) -> bool {
        kind.admits(self.mode, self.state, Boundary::of(self.boundary))
    }

    pub fn event(&self, seq: u64, id: AccountId) -> ApiEvent {
        ApiEvent::Account {
            seq,
            id,
            state: self.state,
            hold: Box::new(self.hold),
            failure: self.failure.clone(),
            phase: self.phase,
        }
    }
}

#[derive(Debug, Default)]
pub struct Views(HashMap<AccountId, AccountView>);

impl Views {
    pub fn get(&self, id: AccountId) -> Option<&AccountView> {
        self.0.get(&id)
    }

    pub fn forget(&mut self, id: AccountId) {
        self.0.remove(&id);
    }

    pub fn refresh(
        &mut self,
        conn: &Connection,
        id: AccountId,
    ) -> Result<Option<&AccountView>, ProjectError> {
        match AccountView::read(conn, id)? {
            Some(mut view) => {
                if let Some(old) = self.0.get(&id) {
                    view.phase = old.phase;
                    view.progress = old.progress;
                }
                Ok(Some(self.0.entry(id).insert_entry(view).into_mut()))
            }
            None => {
                self.0.remove(&id);
                Ok(None)
            }
        }
    }

    pub fn set_phase(
        &mut self,
        conn: &Connection,
        id: AccountId,
        phase: Option<PhaseView>,
    ) -> Result<Option<&AccountView>, ProjectError> {
        if !self.0.contains_key(&id) && self.refresh(conn, id)?.is_none() {
            return Ok(None);
        }
        Ok(self.0.get_mut(&id).map(|view| {
            if phase.is_none_or(|phase| {
                view.progress
                    .is_some_and(|progress| progress.ty != phase.ty)
            }) {
                view.progress = None;
            }
            view.phase = phase;
            &*view
        }))
    }

    pub fn set_progress(&mut self, id: AccountId, progress: ProgressView) {
        if let Some(view) = self.0.get_mut(&id) {
            view.progress = Some(progress);
        }
    }
}
