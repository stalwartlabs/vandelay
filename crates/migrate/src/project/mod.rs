/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod atomic;
pub mod binding;
pub mod draft;
pub mod error;
pub mod id;
pub mod lock;
pub mod runner_file;
pub mod slug;

use std::fs::DirBuilder;
use std::path::{Path, PathBuf};

pub use self::error::ProjectError;

const PLAN: &str = "plan.toml";
const STATE: &str = "state.sqlite";
const VAULT: &str = "secrets.vault";
const LOCK: &str = ".lock";
const RUNNER: &str = "runner.json";
pub(crate) const ACCOUNTS: &str = "accounts";
const LOGS: &str = "logs";
const REPORTS: &str = "reports";
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
const SUBDIRS: [&str; 3] = [ACCOUNTS, LOGS, REPORTS];

pub fn create_private_dir(path: &Path) -> Result<(), ProjectError> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(PRIVATE_DIR_MODE);
    }
    builder.create(path).map_err(ProjectError::io(path))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDir {
    root: PathBuf,
}

impl ProjectDir {
    pub fn new(root: impl Into<PathBuf>) -> ProjectDir {
        ProjectDir { root: root.into() }
    }

    pub fn create(&self) -> Result<(), ProjectError> {
        SUBDIRS
            .iter()
            .try_for_each(|sub| create_private_dir(&self.root.join(sub)))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn plan(&self) -> PathBuf {
        self.root.join(PLAN)
    }

    pub fn state(&self) -> PathBuf {
        self.root.join(STATE)
    }

    pub fn vault(&self) -> PathBuf {
        self.root.join(VAULT)
    }

    pub fn lock(&self) -> PathBuf {
        self.root.join(LOCK)
    }

    pub fn runner_file(&self) -> PathBuf {
        self.root.join(RUNNER)
    }

    pub fn accounts(&self) -> PathBuf {
        self.root.join(ACCOUNTS)
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join(LOGS)
    }

    pub fn reports(&self) -> PathBuf {
        self.root.join(REPORTS)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/project/tests.rs"]
mod tests;
