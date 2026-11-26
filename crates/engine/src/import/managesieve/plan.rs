/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use crate::archive::rows::SieveScriptRecord;
use crate::archive::{LocalId, SourceId, Store};
use crate::error::Error;
use crate::sync::PlanCounts;

pub(super) struct ServerScript {
    pub name: String,
    pub active: bool,
    pub hash: [u8; 32],
    pub bytes: Vec<u8>,
}

impl ServerScript {
    pub fn new(name: String, active: bool, bytes: Vec<u8>) -> ServerScript {
        ServerScript {
            name,
            active,
            hash: *blake3::hash(&bytes).as_bytes(),
            bytes,
        }
    }
}

pub(super) struct Unreadable {
    pub name: String,
    pub active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PresentOutcome {
    Unchanged,
    ActiveOnly,
    ContentUpdated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StoredScript {
    pub hash: Option<[u8; 32]>,
    pub active: bool,
}

#[derive(Default)]
pub(super) struct LocalScripts {
    ids: HashMap<String, LocalId>,
    stored: HashMap<LocalId, StoredScript>,
}

impl LocalScripts {
    pub fn load(store: Store<'_>, source: SourceId) -> Result<LocalScripts, Error> {
        let ids = store.sieve_ids(source).all()?;
        let stored = store
            .sieve_scripts()
            .managesieve_states(source)?
            .into_iter()
            .map(|state| {
                (
                    state.id,
                    StoredScript {
                        hash: state.hash,
                        active: state.is_active,
                    },
                )
            })
            .collect();
        Ok(LocalScripts { ids, stored })
    }

    fn stored(&self, local: LocalId) -> StoredScript {
        self.stored.get(&local).copied().unwrap_or(StoredScript {
            hash: None,
            active: false,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Action<'p> {
    New(&'p ServerScript),
    Present {
        script: &'p ServerScript,
        local: LocalId,
        stored: StoredScript,
        outcome: PresentOutcome,
    },
    Unreadable {
        local: LocalId,
        active: bool,
    },
    Vanished {
        name: &'p str,
        local: LocalId,
    },
}

pub(super) struct Plan<'p> {
    pub actions: Vec<Action<'p>>,
}

impl<'p> Plan<'p> {
    pub fn compute(
        server: &'p [ServerScript],
        unreadable: &'p [Unreadable],
        local: &'p LocalScripts,
    ) -> Plan<'p> {
        let mut actions = Vec::with_capacity(server.len() + unreadable.len());
        let mut server_names: HashSet<&str> =
            HashSet::with_capacity(server.len() + unreadable.len());
        for script in server {
            server_names.insert(&script.name);
            let action = match local.ids.get(&script.name) {
                None => Action::New(script),
                Some(&id) => {
                    let stored = local.stored(id);
                    let outcome = if stored.hash != Some(script.hash) {
                        PresentOutcome::ContentUpdated
                    } else if stored.active != script.active {
                        PresentOutcome::ActiveOnly
                    } else {
                        PresentOutcome::Unchanged
                    };
                    Action::Present {
                        script,
                        local: id,
                        stored,
                        outcome,
                    }
                }
            };
            actions.push(action);
        }
        for script in unreadable {
            server_names.insert(&script.name);
            if let Some(&id) = local.ids.get(&script.name) {
                actions.push(Action::Unreadable {
                    local: id,
                    active: script.active,
                });
            }
        }
        actions.extend(
            local
                .ids
                .iter()
                .filter(|(name, _)| !server_names.contains(name.as_str()))
                .map(|(name, &id)| Action::Vanished { name, local: id }),
        );
        Plan { actions }
    }

    pub fn counts(&self) -> PlanCounts {
        let mut plan = PlanCounts::default();
        for action in &self.actions {
            match action {
                Action::New(_) => plan.new += 1,
                Action::Present { .. } | Action::Unreadable { .. } => plan.present += 1,
                Action::Vanished { .. } => plan.vanished += 1,
            }
        }
        plan
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScriptWriter<'a> {
    pub store: Store<'a>,
    pub source: SourceId,
}

impl ScriptWriter<'_> {
    pub fn insert(&self, script: &ServerScript) -> Result<LocalId, Error> {
        let blob = self.store.blobs().intern(&script.bytes)?;
        let local = self.store.sieve_scripts().insert(&SieveScriptRecord {
            name: Some(&script.name),
            is_active: false,
            blob,
        })?;
        self.store
            .sieve_ids(self.source)
            .insert(&script.name, local)?;
        Ok(local)
    }

    pub fn update_content(
        &self,
        local: LocalId,
        stored: StoredScript,
        script: &ServerScript,
    ) -> Result<(), Error> {
        let blob = self.store.blobs().intern(&script.bytes)?;
        self.store.sieve_scripts().update(
            local,
            &SieveScriptRecord {
                name: Some(&script.name),
                is_active: stored.active,
                blob,
            },
        )?;
        Ok(())
    }

    pub fn delete(&self, name: &str, local: LocalId) -> Result<(), Error> {
        self.store.sieve_scripts().delete(local)?;
        self.store.sieve_ids(self.source).delete(name)?;
        Ok(())
    }

    pub fn assign_active(&self, active: Option<LocalId>) -> Result<(), Error> {
        self.store.sieve_scripts().set_active(active)?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/managesieve/plan/tests.rs"]
mod tests;
