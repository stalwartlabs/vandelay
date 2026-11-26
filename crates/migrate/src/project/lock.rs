/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::runner_file::RunnerInfo;
use super::{ProjectDir, ProjectError};

const PROBE_WAIT: Duration = Duration::from_secs(1);
const PROBE_POLL: Duration = Duration::from_millis(1);

#[derive(Debug)]
pub struct ProjectLock {
    _file: File,
}

impl ProjectLock {
    pub fn acquire(dir: &ProjectDir) -> Result<ProjectLock, ProjectError> {
        match ProjectLock::try_acquire(dir) {
            Err(busy @ ProjectError::Busy { .. }) => {
                RunnerInfo::check_protocol(dir)?;
                Err(busy)
            }
            Ok(lock) => {
                RunnerInfo::remove(dir)?;
                Ok(lock)
            }
            Err(error) => Err(error),
        }
    }

    pub fn is_held(dir: &ProjectDir) -> Result<bool, ProjectError> {
        let path = dir.lock();
        match ProjectLock::open(&path)?.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(source)) => Err(ProjectError::Io { path, source }),
        }
    }

    fn try_acquire(dir: &ProjectDir) -> Result<ProjectLock, ProjectError> {
        let path = dir.lock();
        let file = ProjectLock::open(&path)?;
        let deadline = Instant::now() + PROBE_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(ProjectLock { _file: file }),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(source)) => return Err(ProjectError::Io { path, source }),
            }
            match file.try_lock_shared() {
                Ok(()) => file.unlock().map_err(ProjectError::io(&path))?,
                Err(TryLockError::WouldBlock) => return Err(ProjectError::Busy { path }),
                Err(TryLockError::Error(source)) => return Err(ProjectError::Io { path, source }),
            }
            if Instant::now() >= deadline {
                return Err(ProjectError::Busy { path });
            }
            thread::sleep(PROBE_POLL);
        }
    }

    fn open(path: &Path) -> Result<File, ProjectError> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(ProjectError::io(path))
    }
}
