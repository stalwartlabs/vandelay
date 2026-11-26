/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
pub mod attempt;
pub(crate) mod command;
pub mod ctx;
mod dispatch;
pub mod hub;
mod listen;
pub mod logs;
pub mod mode;
pub mod secrets;
pub mod state;
pub mod view;

use std::net::SocketAddr;
use std::path::Path;
use std::process;
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use crossbeam_channel::{Receiver, bounded, unbounded};
use time::OffsetDateTime;
use vandelay_engine::error::ExitStatus;

use crate::control::{Control, LocalControl};
#[cfg(vandelay_tests)]
use crate::failpoint;
use crate::flow::api::Actor;
use crate::flow::backend::Backend;
use crate::flow::ops::finished_at;
use crate::jobs::AccountId;
use crate::project::binding::Identities;
use crate::project::lock::ProjectLock;
use crate::project::runner_file::{ControlToken, RunnerInfo};
use crate::project::{ProjectDir, ProjectError};
use crate::secrets::{Unlock, Vault, VaultThread};
use crate::state::audit::{AuditMark, PipelineStop};
use crate::state::{StateStore, StateThread};

use self::dispatch::{Dispatcher, LoadedPlan, Setup};
use self::listen::Listener;

pub use self::ctx::{JobCtx, TargetConnect, TargetConnectError};
pub use self::hub::{Hub, Subscription, Totals};
pub use self::mode::{Activity, QuietStop, RunnerMode};
pub use self::secrets::{AskScope, AskSlot, EnvSecrets, SecretError};
pub use self::state::RunnerState;

pub(crate) use self::dispatch::InspectJob;

const DISPATCHER_THREAD: &str = "runner";

#[derive(Debug)]
pub struct Runner {
    dir: ProjectDir,
    mode: RunnerMode,
    control: LocalControl,
    ended: Ended,
    first_seq: u64,
    threads: Option<Threads>,
    listener: Option<Listener>,
    _lock: ProjectLock,
}

#[derive(Debug, Clone)]
pub struct Ended(Receiver<()>);

impl Ended {
    pub fn wait(&self) {
        let _ = self.0.recv();
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Ending {
    #[default]
    Settled,
    StoppedWithWork,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub account: AccountId,
    pub address: Box<str>,
    pub items: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunEnd {
    pub stops: Vec<PipelineStop>,
    pub ending: Ending,
    pub leftovers: Vec<Leftover>,
}

impl RunEnd {
    pub fn exit_status(&self) -> ExitStatus {
        self.stops
            .first()
            .map_or(ExitStatus::Ok, PipelineStop::exit_status)
    }
}

#[derive(Debug)]
struct Threads {
    dispatcher: JoinHandle<Result<RunEnd, ProjectError>>,
    state: StateThread,
    vault: VaultThread,
}

impl Runner {
    pub fn open(
        dir: &Path,
        mode: RunnerMode,
        unlock: &Unlock,
        env: EnvSecrets,
    ) -> Result<Runner, ProjectError> {
        #[cfg(vandelay_tests)]
        let failpoints = failpoint::from_env()?;
        let dir = ProjectDir::new(dir);
        let lock = ProjectLock::acquire(&dir)?;
        RunnerInfo::remove(&dir)?;
        let store = StateStore::open(&dir.state())?;
        let (reader, _) = StateStore::open_read_only(&dir.state())?;
        if mode != RunnerMode::Foreground
            && finished_at(&reader, OffsetDateTime::now_utc())?.is_some()
        {
            return Err(ProjectError::Finished);
        }
        let vault = Vault::open(&dir.vault(), &store.meta().project_id, unlock)?;
        let scope = store.meta().scope;
        let plan = LoadedPlan::load(&dir, scope)?;
        plan.identities.check(&Identities::bound(&reader)?)?;
        let audit_mark = AuditMark::read(&reader)?;
        let (vault_thread, vault) = VaultThread::spawn(vault)?;
        let (state_thread, state) = store.spawn()?;
        let (notify, commands) = unbounded();
        let (ending, ended) = bounded::<()>(0);
        let first_seq = start_seq();
        let setup = Setup {
            mode,
            dir: dir.clone(),
            state,
            reader,
            scope,
            plan,
            vault,
            env,
            #[cfg(vandelay_tests)]
            failpoints,
            first_seq,
            audit_mark,
            commands,
            notify: notify.clone(),
        };
        let dispatcher = thread::Builder::new()
            .name(DISPATCHER_THREAD.into())
            .spawn(move || {
                let _ending = ending;
                Dispatcher::new(setup).run()
            })
            .map_err(|source| ProjectError::Spawn {
                what: DISPATCHER_THREAD,
                source,
            })?;
        Ok(Runner {
            dir,
            mode,
            control: LocalControl::new(notify),
            ended: Ended(ended),
            first_seq,
            threads: Some(Threads {
                dispatcher,
                state: state_thread,
                vault: vault_thread,
            }),
            listener: None,
            _lock: lock,
        })
    }

    pub fn serve_control(&mut self) -> Result<SocketAddr, ProjectError> {
        if let Some(listener) = &self.listener {
            return Ok(listener.addr());
        }
        let (listener, addr) = Listener::bind()?;
        let token = ControlToken::generate()?;
        RunnerInfo::new(
            process::id(),
            addr.port(),
            token.clone(),
            self.mode.kind(),
            OffsetDateTime::now_utc(),
        )
        .write(&self.dir)?;
        match Listener::spawn(listener, addr, token, self.control.clone()) {
            Ok(listener) => {
                self.listener = Some(listener);
                Ok(addr)
            }
            Err(error) => {
                let _ = RunnerInfo::remove(&self.dir);
                Err(error)
            }
        }
    }

    pub fn control(&self) -> Control {
        Control::Local(self.control.clone())
    }

    pub fn adopt_unsaved(&self, actor: &Actor, backend: &Backend) -> Result<(), ProjectError> {
        match backend {
            Backend::Session(session) => session
                .unsaved()
                .map_or(Ok(()), |unsaved| self.control.unsaved(actor, unsaved)),
            Backend::Control(_) => Ok(()),
        }
    }

    pub fn ended(&self) -> Ended {
        self.ended.clone()
    }

    pub fn first_seq(&self) -> u64 {
        self.first_seq
    }

    pub fn join(mut self) -> Result<RunEnd, ProjectError> {
        self.shut_down()
    }

    fn shut_down(&mut self) -> Result<RunEnd, ProjectError> {
        let Some(Threads {
            dispatcher,
            state,
            vault,
        }) = self.threads.take()
        else {
            return Ok(RunEnd::default());
        };
        let served = dispatcher
            .join()
            .map_err(|_| ProjectError::ThreadPanicked {
                what: DISPATCHER_THREAD,
            })
            .and_then(|result| result);
        let removed = RunnerInfo::remove(&self.dir);
        if let Some(listener) = self.listener.take() {
            listener.close();
        }
        let stored = state.join().and(vault.join());
        let end = served?;
        stored.and(removed).map(|()| end)
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        if self.threads.is_some() {
            let _ = self.control.stop();
            let _ = self.shut_down();
        }
    }
}

fn start_seq() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
        })
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/runner/tests.rs"]
pub(crate) mod tests;
