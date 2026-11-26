/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use vandelay_migrate::control::LocalControl;
use vandelay_migrate::flow::api::{Actor, ApiError, ApiErrorKind, ProjectEntry, Request, Response};
use vandelay_migrate::flow::backend::Backend;
use vandelay_migrate::flow::id::TableId;
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::session::Session;
use vandelay_migrate::flow::table::TableQuery;
use vandelay_migrate::plan::Scope;
use vandelay_migrate::project::{ProjectDir, ProjectError};
use vandelay_migrate::runner::{Ending, EnvSecrets, QuietStop, Runner, RunnerMode};
use vandelay_migrate::secrets::{Unlock, VaultFile};
use zeroize::Zeroizing;

use crate::hold::{HELD_PATIENCE, Resolved};

pub enum Job {
    Start {
        session: Arc<Session>,
        call: StartCall,
    },
    Request {
        backend: Arc<Backend>,
        actor: Arc<Actor>,
        request: Box<Request>,
    },
    Read {
        backend: Arc<Backend>,
        actor: Arc<Actor>,
        table: TableId,
        query: TableQuery,
    },
    Resolve {
        dir: PathBuf,
        root: Option<PathBuf>,
        patience: Duration,
        delay: Duration,
    },
    Embed {
        dir: PathBuf,
        secret: EmbedSecret,
        actor: Arc<Actor>,
        backend: Arc<Backend>,
    },
    QuietStop(LocalControl),
    Join(Box<Runner>),
}

pub enum EmbedSecret {
    KeyFile(PathBuf),
    Passphrase {
        passphrase: Zeroizing<String>,
        repeat: Option<Zeroizing<String>>,
    },
}

enum EmbedFailed {
    Mismatch,
    Project(ProjectError),
}

impl From<ProjectError> for EmbedFailed {
    fn from(error: ProjectError) -> EmbedFailed {
        EmbedFailed::Project(error)
    }
}

pub enum StartCall {
    Projects,
    Create { dir: PathBuf, scope: Scope },
    Open { dir: PathBuf },
}

pub struct Bound {
    pub resolved: Resolved,
    pub entry: ProjectEntry,
}

pub enum JobOutput {
    Bound(Result<Box<Bound>, Box<ApiError>>),
    Response(Result<Box<Response>, Box<ApiError>>),
    Lost(Box<ApiError>),
    Resolved(Result<Box<Resolved>, Box<ApiError>>),
    Embedded(Result<Box<Runner>, Box<ApiError>>),
    QuietStop(Result<QuietStop, Box<ApiError>>),
    Joined(Result<Ending, Box<ApiError>>),
}

impl Job {
    pub fn is_read_only(&self) -> bool {
        match self {
            Job::Start { call, .. } => matches!(call, StartCall::Projects),
            Job::Request { request, .. } => is_read_only(request),
            Job::Read { .. } | Job::Resolve { .. } => true,
            Job::Embed { .. } | Job::QuietStop(_) | Job::Join(_) => false,
        }
    }

    pub fn run(self) -> JobOutput {
        match self {
            Job::Start { session, call } => match call {
                StartCall::Projects => {
                    JobOutput::Response(answered(session.request(Request::Projects)))
                }
                StartCall::Create { dir, scope } => {
                    JobOutput::Bound(Bound::new(session.create(dir, scope)))
                }
                StartCall::Open { dir } => JobOutput::Bound(Bound::new(session.open(dir))),
            },
            Job::Request {
                backend,
                actor,
                request,
            } => match backend.request(&actor, *request) {
                Ok(response) => JobOutput::Response(answered(response)),
                Err(error @ (ProjectError::RunnerClosed | ProjectError::RunnerLost)) => {
                    JobOutput::Lost(Box::new(ApiError::from(&error)))
                }
                Err(error) => JobOutput::Response(Err(Box::new(ApiError::from(&error)))),
            },
            Job::Read {
                backend,
                actor,
                table,
                query,
            } => {
                if let Backend::Session(session) = &*backend {
                    return JobOutput::Response(answered(session.query(table, &query)));
                }
                Job::Request {
                    backend,
                    actor,
                    request: Box::new(Request::Query { table, query }),
                }
                .run()
            }
            Job::Resolve {
                dir,
                root,
                patience,
                delay,
            } => {
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                JobOutput::Resolved(
                    Resolved::resolve(&dir, root, patience)
                        .map(Box::new)
                        .map_err(Box::new),
                )
            }
            Job::Embed {
                dir,
                secret,
                actor,
                backend,
            } => JobOutput::Embedded(secret.open(&dir, &actor, &backend)),
            Job::QuietStop(control) => JobOutput::QuietStop(
                control
                    .stop_if_quiet()
                    .map_err(|error| Box::new(ApiError::from(&error))),
            ),
            Job::Join(runner) => JobOutput::Joined(
                runner
                    .join()
                    .map(|end| end.ending)
                    .map_err(|error| Box::new(ApiError::from(&error))),
            ),
        }
    }
}

impl EmbedSecret {
    fn open(
        self,
        dir: &Path,
        actor: &Actor,
        backend: &Backend,
    ) -> Result<Box<Runner>, Box<ApiError>> {
        let failed = |error: &ProjectError| Box::new(ApiError::from(error));
        let project = ProjectDir::new(dir);
        if project.finished().map_err(|error| failed(&error))? {
            return Err(failed(&ProjectError::Finished));
        }
        let unlock = project
            .prepare_vault(|vault| match self {
                EmbedSecret::KeyFile(path) => Ok(Unlock::KeyFile(path)),
                EmbedSecret::Passphrase { passphrase, repeat } => match vault {
                    VaultFile::Missing if repeat.as_deref() != Some(&*passphrase) => {
                        Err(EmbedFailed::Mismatch)
                    }
                    VaultFile::Present | VaultFile::Missing => Ok(Unlock::Passphrase(passphrase)),
                },
            })
            .map_err(|error| match error {
                EmbedFailed::Mismatch => Box::new(ApiError::new(
                    ApiErrorKind::Usage,
                    Msg::UiPassphraseMismatch,
                    Box::default(),
                )),
                EmbedFailed::Project(error) => failed(&error),
            })?;
        let mut runner = Runner::open(dir, RunnerMode::Embedded, &unlock, env_secrets())
            .map_err(|error| failed(&error))?;
        runner
            .adopt_unsaved(actor, backend)
            .map_err(|error| failed(&error))?;
        runner.serve_control().map_err(|error| failed(&error))?;
        Ok(Box::new(runner))
    }
}

fn env_secrets() -> EnvSecrets {
    Arc::new(|name: &str| env::var(name).ok().map(Zeroizing::new))
}

fn answered(response: Response) -> Result<Box<Response>, Box<ApiError>> {
    match response {
        Response::Error(error) => Err(error),
        response => Ok(Box::new(response)),
    }
}

impl Bound {
    fn new(result: Result<(Session, ProjectEntry), ApiError>) -> Result<Box<Self>, Box<ApiError>> {
        let (session, entry) = result?;
        let resolved = Resolved::bind(session, &entry.dir, HELD_PATIENCE)?;
        Ok(Box::new(Self { resolved, entry }))
    }
}

fn is_read_only(request: &Request) -> bool {
    matches!(
        request,
        Request::Projects
            | Request::Step { .. }
            | Request::Query { .. }
            | Request::Account { .. }
            | Request::AccountLog { .. }
            | Request::Inspect { .. }
    )
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/tui/src/job/tests.rs"]
mod tests;
