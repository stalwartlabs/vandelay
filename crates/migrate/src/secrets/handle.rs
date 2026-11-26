/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use vandelay_engine::net::token::Secret;
use zeroize::Zeroizing;

use super::Vault;
use super::password::{TempKey, TempPasswords};
use crate::plan::Plan;
use crate::project::ProjectError;

const THREAD_NAME: &str = "vault";

type Job = Box<dyn FnOnce(&mut Held) + Send>;

struct Held {
    vault: Option<Vault>,
    answers: HashMap<Box<str>, Kept>,
    generation: u64,
}

struct Kept {
    answered: Answered,
    plan: Arc<Plan>,
    confirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Generation(u64);

pub type AnswerReads = Vec<(Box<str>, Generation)>;

#[derive(Clone)]
pub struct Answered {
    pub value: Zeroizing<String>,
    pub generation: Generation,
}

#[derive(Debug, Clone)]
pub struct VaultHandle {
    jobs: Sender<Job>,
}

#[derive(Debug)]
pub struct VaultThread {
    handle: JoinHandle<()>,
}

impl VaultThread {
    pub fn spawn(vault: Vault) -> Result<(VaultThread, VaultHandle), ProjectError> {
        let (jobs, queue) = unbounded();
        let held = Held {
            vault: Some(vault),
            answers: HashMap::new(),
            generation: 0,
        };
        let handle = thread::Builder::new()
            .name(THREAD_NAME.into())
            .spawn(move || serve(held, queue))
            .map_err(|source| ProjectError::Spawn {
                what: THREAD_NAME,
                source,
            })?;
        Ok((VaultThread { handle }, VaultHandle { jobs }))
    }

    pub fn join(self) -> Result<(), ProjectError> {
        self.handle
            .join()
            .map_err(|_| ProjectError::ThreadPanicked { what: THREAD_NAME })
    }
}

impl VaultHandle {
    pub fn get(&self, key: &str) -> Result<Option<Zeroizing<String>>, ProjectError> {
        let key = Box::<str>::from(key);
        self.call(move |held| {
            Ok(held
                .vault
                .as_ref()
                .and_then(|vault| vault.get(&key))
                .map(copy))
        })
    }

    pub fn insert(&self, key: &str, value: Secret) -> Result<(), ProjectError> {
        let key = Box::<str>::from(key);
        self.call(move |held| held.open()?.insert(&key, value))
    }

    pub fn remove(&self, key: &str) -> Result<bool, ProjectError> {
        let key = Box::<str>::from(key);
        self.call(move |held| match held.vault.as_mut() {
            Some(vault) => vault.remove(&key),
            None => Ok(false),
        })
    }

    pub fn temp_passwords(
        &self,
        keys: Vec<TempKey>,
        length: u8,
    ) -> Result<TempPasswords, ProjectError> {
        self.call(move |held| held.open()?.temp_passwords(&keys, length))
    }

    pub fn stored_temp_passwords(&self, keys: Vec<TempKey>) -> Result<TempPasswords, ProjectError> {
        self.call(move |held| {
            Ok(held
                .vault
                .as_ref()
                .map_or_else(TempPasswords::default, |vault| {
                    vault.stored_temp_passwords(&keys)
                }))
        })
    }

    pub fn answer(
        &self,
        key: &str,
        value: Zeroizing<String>,
        plan: Arc<Plan>,
    ) -> Result<Answered, ProjectError> {
        let key = Box::<str>::from(key);
        self.call(move |held| {
            held.generation = held.generation.wrapping_add(1);
            let answered = Answered {
                value,
                generation: Generation(held.generation),
            };
            held.answers.insert(
                key,
                Kept {
                    answered: answered.clone(),
                    plan,
                    confirmed: false,
                },
            );
            Ok(answered)
        })
    }

    pub fn answered(&self, key: &str, plan: Arc<Plan>) -> Result<Option<Answered>, ProjectError> {
        let key = Box::<str>::from(key);
        self.call(move |held| {
            Ok(held
                .answers
                .get(&key)
                .filter(|kept| kept.plan.same_secret_section(&plan, &key))
                .map(|kept| kept.answered.clone()))
        })
    }

    pub fn forget(&self, read: AnswerReads) -> Result<(), ProjectError> {
        self.call(move |held| {
            for (key, generation) in read {
                if let Entry::Occupied(entry) = held.answers.entry(key)
                    && entry.get().is(generation)
                    && !entry.get().confirmed
                {
                    entry.remove();
                }
            }
            Ok(())
        })
    }

    pub fn forget_refused(
        &self,
        key: Box<str>,
        generation: Generation,
    ) -> Result<(), ProjectError> {
        self.call(move |held| {
            if let Entry::Occupied(entry) = held.answers.entry(key)
                && entry.get().is(generation)
            {
                entry.remove();
            }
            Ok(())
        })
    }

    pub fn confirm(&self, read: AnswerReads) -> Result<(), ProjectError> {
        self.call(move |held| {
            for (key, generation) in read {
                if let Some(kept) = held.answers.get_mut(&key)
                    && kept.is(generation)
                {
                    kept.confirmed = true;
                }
            }
            Ok(())
        })
    }

    pub fn wipe(&self) -> Result<bool, ProjectError> {
        self.call(|held| {
            let Some(vault) = &held.vault else {
                return Ok(false);
            };
            let removed = Vault::wipe(vault.path())?;
            held.vault = None;
            held.answers.clear();
            Ok(removed)
        })
    }

    fn call<R, F>(&self, job: F) -> Result<R, ProjectError>
    where
        R: Send + 'static,
        F: FnOnce(&mut Held) -> Result<R, ProjectError> + Send + 'static,
    {
        let (reply, answer) = bounded(1);
        self.jobs
            .send(Box::new(move |held| {
                let _ = reply.send(job(held));
            }))
            .map_err(|_| ProjectError::VaultClosed)?;
        answer.recv().map_err(|_| ProjectError::VaultClosed)?
    }
}

impl Held {
    fn open(&mut self) -> Result<&mut Vault, ProjectError> {
        self.vault.as_mut().ok_or(ProjectError::VaultWiped)
    }
}

impl Kept {
    fn is(&self, generation: Generation) -> bool {
        self.answered.generation == generation
    }
}

impl fmt::Debug for Answered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Answered")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

fn copy(secret: &Secret) -> Zeroizing<String> {
    Zeroizing::new(secret.expose().to_owned())
}

fn serve(mut held: Held, queue: Receiver<Job>) {
    for job in queue {
        job(&mut held);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/secrets/handle/tests.rs"]
mod tests;
