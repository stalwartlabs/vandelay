/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
pub mod filter;
pub mod frame;
pub mod local;
pub mod presence;
pub mod remote;

use std::ops::ControlFlow;
use std::path::Path;
use std::thread;

use crossbeam_channel::{bounded, select};

use crate::flow::api::{Actor, Request, Response};
use crate::flow::event::ApiEvent;
use crate::project::ProjectError;
use crate::runner::Subscription;

pub use self::filter::EventFilter;
pub use self::frame::MAX_CONTROL_CLIENTS;
pub use self::local::LocalControl;
pub use self::presence::Presence;
pub use self::remote::RemoteControl;

const REQUEST_THREAD: &str = "control-request";

#[derive(Debug, Clone)]
pub enum Control {
    Local(LocalControl),
    Remote(RemoteControl),
}

impl Control {
    pub fn connect(dir: &Path) -> Result<Option<Control>, ProjectError> {
        Ok(RemoteControl::connect(dir)?.map(Control::Remote))
    }

    pub fn request(&self, actor: &Actor, request: Request) -> Result<Response, ProjectError> {
        match self {
            Control::Local(local) => local.request(actor, request),
            Control::Remote(remote) => remote.request(actor, request),
        }
    }

    pub fn request_watching(
        &self,
        actor: &Actor,
        request: Request,
        subscription: &Subscription,
        on_event: &mut dyn FnMut(&ApiEvent) -> ControlFlow<()>,
    ) -> Result<Option<Response>, ProjectError> {
        let (sent, answer) = bounded(1);
        let control = self.clone();
        let actor = actor.clone();
        thread::Builder::new()
            .name(REQUEST_THREAD.into())
            .spawn(move || {
                let _ = sent.send(control.request(&actor, request));
            })
            .map_err(|source| ProjectError::Spawn {
                what: REQUEST_THREAD,
                source,
            })?;
        let panicked = |_| ProjectError::ThreadPanicked {
            what: REQUEST_THREAD,
        };
        let events = subscription.events();
        loop {
            select! {
                recv(answer) -> answered => return answered.map_err(panicked)?.map(Some),
                recv(events) -> event => {
                    let Ok(event) = event else {
                        return answer.recv().map_err(panicked)?.map(Some);
                    };
                    if on_event(&event).is_break() {
                        return Ok(None);
                    }
                }
            }
        }
    }

    pub fn subscribe(
        &self,
        filter: EventFilter,
        after: Option<u64>,
    ) -> Result<Subscription, ProjectError> {
        match self {
            Control::Local(local) => local.subscribe(filter, after),
            Control::Remote(remote) => remote.subscribe(filter, after),
        }
    }

    pub fn stop(&self) -> Result<(), ProjectError> {
        match self {
            Control::Local(local) => local.stop(),
            Control::Remote(remote) => remote.stop(),
        }
    }
}
