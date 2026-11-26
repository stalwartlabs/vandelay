/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::ConnectError;
use crate::zimbra::inventory::Directory;

#[derive(Debug, Clone, Default)]
pub struct Snapshots(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    slot: Mutex<Slot>,
    building: Mutex<()>,
}

#[derive(Debug, Default)]
struct Slot {
    epoch: u64,
    zimbra: Option<Arc<Directory>>,
}

enum Lookup {
    Hit(Arc<Directory>),
    Miss,
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Shared,
    Built,
}

#[derive(Debug)]
pub struct Pinned {
    shared: Snapshots,
    epoch: AtomicU64,
}

#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    shared: Snapshots,
    epoch: u64,
    zimbra: Mutex<Option<(Arc<Directory>, Origin)>>,
}

impl Snapshots {
    pub fn clear(&self) {
        let mut slot = self.0.slot();
        slot.epoch = slot.epoch.wrapping_add(1);
        slot.zimbra = None;
    }

    pub fn pinned(&self) -> Pinned {
        Pinned {
            shared: self.clone(),
            epoch: AtomicU64::new(self.0.slot().epoch),
        }
    }

    #[cfg(vandelay_tests)]
    pub fn epoch(&self) -> u64 {
        self.0.slot().epoch
    }
}

impl Pinned {
    pub fn renew(&self) {
        let mut slot = self.shared.0.slot();
        if slot.epoch == self.epoch.load(Ordering::Relaxed) {
            slot.epoch = slot.epoch.wrapping_add(1);
            slot.zimbra = None;
            self.epoch.store(slot.epoch, Ordering::Relaxed);
        }
    }

    #[cfg(vandelay_tests)]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    pub(crate) fn handle(&self) -> Snapshot {
        Snapshot {
            shared: self.shared.clone(),
            epoch: self.epoch.load(Ordering::Relaxed),
            zimbra: Mutex::default(),
        }
    }
}

impl Shared {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lookup(&self, epoch: u64) -> Lookup {
        let slot = self.slot();
        match (&slot.zimbra, slot.epoch == epoch) {
            (_, false) => Lookup::Stale,
            (Some(directory), true) => Lookup::Hit(Arc::clone(directory)),
            (None, true) => Lookup::Miss,
        }
    }

    fn store(&self, epoch: u64, directory: &Arc<Directory>) {
        let mut slot = self.slot();
        if slot.epoch == epoch {
            slot.zimbra = Some(Arc::clone(directory));
        }
    }
}

impl Snapshot {
    pub(crate) fn zimbra(
        &self,
        build: impl FnOnce() -> Result<Directory, ConnectError>,
    ) -> Result<Arc<Directory>, ConnectError> {
        if let Some((directory, _)) = &*self.local() {
            return Ok(Arc::clone(directory));
        }
        let (directory, origin) = self.shared_zimbra(build)?;
        Ok(Arc::clone(
            &self.local().get_or_insert((directory, origin)).0,
        ))
    }

    pub(crate) fn fresh_zimbra(
        &self,
        build: impl FnOnce() -> Result<Directory, ConnectError>,
    ) -> Result<Arc<Directory>, ConnectError> {
        if let Some((directory, Origin::Built)) = &*self.local() {
            return Ok(Arc::clone(directory));
        }
        let directory = Arc::new(build()?);
        self.shared.0.store(self.epoch, &directory);
        *self.local() = Some((Arc::clone(&directory), Origin::Built));
        Ok(directory)
    }

    #[cfg(vandelay_tests)]
    pub(crate) fn is_pinned_to(&self, pinned: &Pinned) -> bool {
        Arc::ptr_eq(&self.shared.0, &pinned.shared.0) && self.epoch == pinned.epoch()
    }

    fn local(&self) -> MutexGuard<'_, Option<(Arc<Directory>, Origin)>> {
        self.zimbra.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn shared_zimbra(
        &self,
        build: impl FnOnce() -> Result<Directory, ConnectError>,
    ) -> Result<(Arc<Directory>, Origin), ConnectError> {
        let shared = &self.shared.0;
        match shared.lookup(self.epoch) {
            Lookup::Hit(directory) => return Ok((directory, Origin::Shared)),
            Lookup::Stale => return Ok((Arc::new(build()?), Origin::Built)),
            Lookup::Miss => {}
        }
        let building = shared
            .building
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match shared.lookup(self.epoch) {
            Lookup::Hit(directory) => Ok((directory, Origin::Shared)),
            Lookup::Stale => {
                drop(building);
                Ok((Arc::new(build()?), Origin::Built))
            }
            Lookup::Miss => {
                let directory = Arc::new(build()?);
                shared.store(self.epoch, &directory);
                Ok((directory, Origin::Built))
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/connect/src/snapshots/tests.rs"]
mod tests;
