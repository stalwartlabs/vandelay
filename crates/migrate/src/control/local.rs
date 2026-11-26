/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use crossbeam_channel::{Sender, bounded};

use crate::flow::api::{Actor, Request, Response};
use crate::flow::session::Unsaved;
use crate::project::ProjectError;
use crate::runner::command::Command;
use crate::runner::{QuietStop, Subscription};

use super::EventFilter;

#[derive(Debug, Clone)]
pub struct LocalControl {
    commands: Sender<Command>,
}

impl LocalControl {
    pub(crate) fn new(commands: Sender<Command>) -> LocalControl {
        LocalControl { commands }
    }

    pub fn request(&self, actor: &Actor, request: Request) -> Result<Response, ProjectError> {
        let (reply, answer) = bounded(1);
        self.send(Command::Request {
            actor: actor.clone(),
            request: Box::new(request),
            reply,
        })?;
        answer.recv().map_err(|_| ProjectError::RunnerClosed)
    }

    pub fn subscribe(
        &self,
        filter: EventFilter,
        after: Option<u64>,
    ) -> Result<Subscription, ProjectError> {
        let (reply, answer) = bounded(1);
        self.send(Command::Subscribe {
            filter,
            after,
            reply,
        })?;
        answer.recv().map_err(|_| ProjectError::RunnerClosed)
    }

    pub(crate) fn unsaved(&self, actor: &Actor, unsaved: Unsaved) -> Result<(), ProjectError> {
        self.send(Command::Unsaved {
            actor: actor.clone(),
            unsaved,
        })
    }

    pub fn stop(&self) -> Result<(), ProjectError> {
        self.send(Command::Stop)
    }

    pub fn stop_if_quiet(&self) -> Result<QuietStop, ProjectError> {
        let (reply, answer) = bounded(1);
        self.send(Command::StopIfQuiet { reply })?;
        answer.recv().map_err(|_| ProjectError::RunnerClosed)
    }

    fn send(&self, command: Command) -> Result<(), ProjectError> {
        self.commands
            .send(command)
            .map_err(|_| ProjectError::RunnerClosed)
    }
}
