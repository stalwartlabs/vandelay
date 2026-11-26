/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::projects::Hold;
use crate::session::Authed;

pub const MAX_PROJECT_STREAMS: usize = 8;
pub const MAX_PROJECT_PENDING: usize = 4;
pub const MAX_SESSION_STREAMS: usize = 2;
pub const RUNNER_LINGER: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub struct Streams {
    held: Shared,
}

#[derive(Debug, Default, Clone)]
struct Shared(Arc<Mutex<Held>>);

#[derive(Debug, Default)]
struct Held {
    next: u64,
    entries: Vec<Entry>,
}

#[derive(Debug)]
struct Entry {
    serial: u64,
    project: Box<str>,
    holder: Holder,
    released: Option<Instant>,
}

#[derive(Debug)]
enum Holder {
    Stream { session: Authed, state: State },
    Pending,
}

#[derive(Debug)]
enum State {
    Reserved(oneshot::Sender<()>),
    Live(oneshot::Sender<()>),
    Superseded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    Streams,
    Pending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

#[derive(Debug)]
pub struct Release {
    held: Shared,
    serial: u64,
    linger: Linger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Linger {
    Runner,
    Off,
}

#[derive(Debug)]
pub struct Stop(oneshot::Receiver<()>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    Superseded,
    Released,
}

#[derive(Debug)]
pub struct Reserved {
    pub release: Release,
    pub stop: Stop,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl From<Hold> for Linger {
    fn from(hold: Hold) -> Linger {
        match hold {
            Hold::Embedded => Linger::Off,
            Hold::Free | Hold::Held | Hold::Attached { .. } => Linger::Runner,
        }
    }
}

impl Budget {
    const fn cap(self) -> usize {
        match self {
            Budget::Streams => MAX_PROJECT_STREAMS,
            Budget::Pending => MAX_PROJECT_PENDING,
        }
    }
}

impl Entry {
    fn counts(&self, now: Instant) -> bool {
        self.released
            .is_none_or(|released| now.saturating_duration_since(released) < RUNNER_LINGER)
    }

    const fn budget(&self) -> Budget {
        self.holder.budget()
    }

    fn live_stream_of(&self, session: &Authed) -> bool {
        self.released.is_none()
            && matches!(
                &self.holder,
                Holder::Stream { session: own, state: State::Live(_) } if own.same_session(session)
            )
    }
}

impl Holder {
    const fn budget(&self) -> Budget {
        match self {
            Holder::Stream { .. } => Budget::Streams,
            Holder::Pending => Budget::Pending,
        }
    }
}

impl Held {
    fn reserve(
        &mut self,
        project: &str,
        holder: Holder,
        linger: Linger,
        shared: &Shared,
    ) -> Result<Release, Full> {
        let now = Instant::now();
        self.entries.retain(|entry| entry.counts(now));
        let budget = holder.budget();
        let used = self
            .entries
            .iter()
            .filter(|entry| entry.budget() == budget && *entry.project == *project)
            .count();
        if used >= budget.cap() {
            return Err(Full);
        }
        let serial = self.next;
        self.next += 1;
        self.entries.push(Entry {
            serial,
            project: project.into(),
            holder,
            released: None,
        });
        Ok(Release {
            held: shared.clone(),
            serial,
            linger,
        })
    }
}

impl Streams {
    pub fn stream(
        &self,
        session: &Authed,
        project: &str,
        linger: Linger,
    ) -> Result<Reserved, Full> {
        let (stop, stopped) = oneshot::channel();
        let holder = Holder::Stream {
            session: session.clone(),
            state: State::Reserved(stop),
        };
        let release = self
            .held
            .lock()
            .reserve(project, holder, linger, &self.held)?;
        Ok(Reserved {
            release,
            stop: Stop(stopped),
        })
    }

    pub fn pending(&self, project: &str, linger: Linger) -> Result<Release, Full> {
        self.held
            .lock()
            .reserve(project, Holder::Pending, linger, &self.held)
    }

    pub fn settle(&self, release: &Release) {
        let mut held = self.held.lock();
        let Some(session) = held.entries.iter_mut().find_map(|entry| {
            if entry.serial != release.serial {
                return None;
            }
            let Holder::Stream { session, state } = &mut entry.holder else {
                return None;
            };
            if matches!(state, State::Reserved(_))
                && let State::Reserved(stop) = mem::replace(state, State::Superseded)
            {
                *state = State::Live(stop);
            }
            Some(session.clone())
        }) else {
            return;
        };
        let mut live = held
            .entries
            .iter()
            .filter(|entry| entry.live_stream_of(&session))
            .count();
        for entry in &mut held.entries {
            if live <= MAX_SESSION_STREAMS {
                break;
            }
            if entry.serial == release.serial || !entry.live_stream_of(&session) {
                continue;
            }
            if let Holder::Stream { state, .. } = &mut entry.holder
                && let State::Live(stop) = mem::replace(state, State::Superseded)
            {
                let _ = stop.send(());
                live -= 1;
            }
        }
    }

    #[cfg(all(test, vandelay_tests))]
    pub fn held(&self, project: &str, budget: Budget) -> usize {
        let now = Instant::now();
        self.held
            .lock()
            .entries
            .iter()
            .filter(|entry| {
                entry.budget() == budget && *entry.project == *project && entry.counts(now)
            })
            .count()
    }
}

impl Stop {
    pub async fn superseded(&mut self) -> Stopped {
        match (&mut self.0).await {
            Ok(()) => Stopped::Superseded,
            Err(_) => Stopped::Released,
        }
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        let mut held = self.held.lock();
        let Some(at) = held
            .entries
            .iter()
            .position(|entry| entry.serial == self.serial)
        else {
            return;
        };
        match self.linger {
            Linger::Runner => {
                if let Some(entry) = held.entries.get_mut(at) {
                    entry.released = Some(Instant::now());
                }
            }
            Linger::Off => {
                held.entries.remove(at);
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/events/streams/tests.rs"]
mod tests;
