/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io;
use std::path::{Path, PathBuf};

use vandelay_engine::error::Error as EngineError;

use super::binding::BoundSide;
use crate::plan::{PlanIssues, Scope};

const UNKNOWN: &str = "unknown";

#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: the project is in use by its runner or another edit", path.display())]
    Busy { path: PathBuf },
    #[error("{}: already exists; refusing to replace it", path.display())]
    Exists { path: PathBuf },
    #[error("{}: a project already exists here", path.display())]
    AlreadyProject { path: PathBuf },
    #[error("{}: malformed runner file: {reason}", path.display())]
    RunnerFile { path: PathBuf, reason: Box<str> },
    #[error(
        "this project's runner is vandelay {} (protocol {}); use that version, or stop it and retry",
        runner_version.as_deref().unwrap_or(UNKNOWN),
        runner_protocol.map_or_else(|| UNKNOWN.to_owned(), |protocol| protocol.to_string())
    )]
    RunnerVersion {
        runner_protocol: Option<u32>,
        runner_version: Option<Box<str>>,
    },
    #[error("state database: {0}")]
    State(#[from] rusqlite::Error),
    #[error("state database is not initialised")]
    StateUninitialised,
    #[error(
        "state.sqlite-wal or -shm is missing and cannot be recreated by this user; run any `migrate` command once as a user who can write the project directory"
    )]
    StateFilesMissing,
    #[error("state database: malformed {what}")]
    StateMalformed { what: &'static str },
    #[error("state database thread stopped")]
    StateClosed,
    #[error("state database write panicked and was rolled back")]
    StatePanicked,
    #[error("{file} has format version {found}; this vandelay supports {supported}")]
    UnsupportedFormat {
        file: &'static str,
        found: u32,
        supported: u32,
    },
    #[error("plan.toml: {reason}")]
    Plan { reason: Box<str> },
    #[error("plan.toml: {0}")]
    PlanInvalid(PlanIssues),
    #[error("plan.toml has scope {}, but this project was created with scope {}; the scope of a project cannot change", plan.as_str(), project.as_str())]
    ScopeChanged { project: Scope, plan: Scope },
    #[error(
        "{side} cannot change after the migration has started: this project uses {bound}; restore it, or create a new project{}",
        .side.new_project_for()
    )]
    SideBound { side: BoundSide, bound: Box<str> },
    #[error("secrets.vault: wrong passphrase or key file, or the file was modified")]
    VaultKey,
    #[error("{}: the secret store is missing; restore it, or wipe the secrets to start a new store", path.display())]
    VaultMissing { path: PathBuf },
    #[error("a temporary password of {length} characters is outside the allowed length")]
    TempPasswordLength { length: u8 },
    #[error("secrets.vault: cannot encrypt the secret store")]
    VaultSeal,
    #[error("secrets.vault: the secret store thread stopped")]
    VaultClosed,
    #[error("secrets.vault: the secret store was wiped by finish")]
    VaultWiped,
    #[error("the migration is finished: the project opens read-only and no runner starts for it")]
    Finished,
    #[error("secrets.vault: malformed file")]
    VaultMalformed,
    #[error("secrets.vault was created with the other unlock method (passphrase or key file)")]
    VaultUnlockKind,
    #[error("{}: a key file holds 32 random bytes in base64", path.display())]
    KeyFile { path: PathBuf },
    #[error("the system random generator failed")]
    Random,
    #[error("account id {id} does not fit a run tag")]
    AccountIdRange { id: i64 },
    #[error("account {id} is not in the project state")]
    UnknownAccount { id: i64 },
    #[error("the project runner has stopped")]
    RunnerClosed,
    #[error(
        "the project runner closed after it received the request; run `vandelay migrate status` to see whether it was applied"
    )]
    RunnerLost,
    #[error("the {what} thread panicked")]
    ThreadPanicked { what: &'static str },
    #[error(transparent)]
    Failpoint(EngineError),
    #[error("cannot start the {what} thread: {source}")]
    Spawn {
        what: &'static str,
        source: io::Error,
    },
}

impl ProjectError {
    pub(crate) fn io(path: &Path) -> impl FnOnce(io::Error) -> ProjectError + '_ {
        move |source| ProjectError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}
