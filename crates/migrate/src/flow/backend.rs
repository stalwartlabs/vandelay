/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::control::Control;
use crate::project::ProjectError;

use super::api::{Actor, Request, Response};
use super::session::Session;

#[derive(Debug)]
pub enum Backend {
    Session(Session),
    Control(Control),
}

impl Backend {
    pub fn request(&self, actor: &Actor, request: Request) -> Result<Response, ProjectError> {
        match self {
            Backend::Session(session) => Ok(session.request(request)),
            Backend::Control(control) => control.request(actor, request),
        }
    }
}
