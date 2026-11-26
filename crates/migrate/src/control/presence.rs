/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::RemoteControl;
use crate::project::lock::ProjectLock;
use crate::project::{ProjectDir, ProjectError};

pub const HELD_POLL: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub enum Presence {
    Remote(RemoteControl),
    Free,
    Held,
}

impl Presence {
    pub fn observe(dir: &Path, patience: Duration) -> Result<Presence, ProjectError> {
        let project = ProjectDir::new(dir);
        let deadline = Instant::now().checked_add(patience);
        loop {
            if let Some(remote) = RemoteControl::connect(dir)? {
                return Ok(Presence::Remote(remote));
            }
            if !ProjectLock::is_held(&project)? {
                return Ok(Presence::Free);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(Presence::Held);
            }
            thread::sleep(HELD_POLL);
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/control/presence/tests.rs"]
mod tests;
