/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::Path;

use crossbeam_channel::{Receiver, Sender, bounded};
use rusqlite::Connection;

use super::Page;
use crate::error::Error;
use crate::logging::Styled;
use crate::types::ObjectType;

pub const INSPECT_CAPACITY: usize = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InspectRequest {
    pub target: Option<ObjectType>,
    pub page: Page,
    pub styled: Styled,
}

pub type InspectPage = Result<Vec<u8>, Error>;

pub type InspectReply = Sender<InspectPage>;

#[derive(Debug, Clone)]
pub struct InspectTap(Receiver<(InspectRequest, InspectReply)>);

impl InspectTap {
    pub fn channel() -> (Sender<(InspectRequest, InspectReply)>, InspectTap) {
        let (tx, rx) = bounded(INSPECT_CAPACITY);
        (tx, InspectTap(rx))
    }

    pub fn serve(&self, conn: &Connection, archive: &Path) {
        for (request, reply) in self.0.try_iter().take(INSPECT_CAPACITY) {
            let mut page = Vec::new();
            let answer = request.write(conn, archive, &mut page).map(|()| page);
            let _ = reply.send(answer);
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/inspect/tap/tests.rs"]
mod tests;
