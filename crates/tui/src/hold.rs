/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use vandelay_migrate::control::{Control, Presence, RemoteControl};
use vandelay_migrate::flow::api::ApiError;
use vandelay_migrate::flow::backend::Backend;
use vandelay_migrate::flow::session::Session;
use vandelay_migrate::project::runner_file::{RunnerInfo, RunnerKind};
use vandelay_migrate::project::{ProjectDir, ProjectError};
use vandelay_migrate::secrets::VaultFile;

use crate::screens::step::Detection;

pub const HELD_PATIENCE: Duration = Duration::from_secs(2);
const IN_USE: &str = "read only: in use by another vandelay process";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Free(VaultFile),
    Held,
    Attached {
        mode: RunnerKind,
        pid: u32,
        since: Option<OffsetDateTime>,
    },
    Embedded,
}

pub struct Resolved {
    pub hold: Hold,
    pub backend: Backend,
}

enum Observed {
    Free(VaultFile),
    Held,
    Remote(RemoteControl, Option<OffsetDateTime>),
}

impl Hold {
    pub const fn runs(self) -> bool {
        matches!(self, Hold::Attached { .. } | Hold::Embedded)
    }

    pub const fn detection(self) -> Detection {
        if self.runs() {
            Detection::Held
        } else {
            Detection::Open
        }
    }

    pub fn write_banner(self, out: &mut String) -> bool {
        match self {
            Hold::Free(_) => return false,
            Hold::Held => out.push_str(IN_USE),
            Hold::Attached { mode, pid, .. } => {
                let _ = write!(out, "{} runner, pid {pid}", mode.name());
            }
            Hold::Embedded => out.push_str("runner in this TUI"),
        }
        true
    }

    pub fn write_farewell(self, out: &mut String) -> bool {
        let Hold::Attached { mode, pid, since } = self else {
            return false;
        };
        let _ = write!(
            out,
            "the run continues in the {} runner, pid {pid}",
            mode.name()
        );
        Self::write_since(out, since);
        true
    }

    fn write_since(out: &mut String, since: Option<OffsetDateTime>) {
        if let Some(at) = since.and_then(|at| at.replace_nanosecond(0).ok())
            && let Ok(at) = at.format(&Rfc3339)
        {
            let _ = write!(out, ", since {at}");
        }
    }
}

impl Resolved {
    pub fn bind(session: Session, dir: &Path, patience: Duration) -> Result<Self, ApiError> {
        Self::from_observed(Observed::observe(dir, patience), || Ok(session))
    }

    pub fn resolve(
        dir: &Path,
        root: Option<PathBuf>,
        patience: Duration,
    ) -> Result<Self, ApiError> {
        Self::from_observed(Observed::observe(dir, patience), || {
            Session::new(root)
                .open(dir.to_path_buf())
                .map(|(session, _)| session)
        })
    }

    fn from_observed(
        observed: Result<Observed, ProjectError>,
        session: impl FnOnce() -> Result<Session, ApiError>,
    ) -> Result<Self, ApiError> {
        let (hold, backend) = match observed.map_err(|error| ApiError::from(&error))? {
            Observed::Remote(remote, since) => (
                Hold::Attached {
                    mode: remote.mode(),
                    pid: remote.pid(),
                    since,
                },
                Backend::Control(Control::Remote(remote)),
            ),
            Observed::Free(vault) => (Hold::Free(vault), Backend::Session(session()?)),
            Observed::Held => (Hold::Held, Backend::Session(session()?)),
        };
        Ok(Self { hold, backend })
    }
}

impl Observed {
    fn observe(dir: &Path, patience: Duration) -> Result<Self, ProjectError> {
        let project = ProjectDir::new(dir);
        match Presence::observe(dir, patience)? {
            Presence::Remote(remote) => {
                let since = RunnerInfo::read(&project)?.map(|info| info.started_at);
                Ok(Self::Remote(remote, since))
            }
            Presence::Free => {
                let path = project.vault();
                match path.try_exists() {
                    Ok(true) => Ok(Self::Free(VaultFile::Present)),
                    Ok(false) => Ok(Self::Free(VaultFile::Missing)),
                    Err(source) => Err(ProjectError::Io { path, source }),
                }
            }
            Presence::Held => Ok(Self::Held),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/tui/src/hold/tests.rs"]
mod tests;
