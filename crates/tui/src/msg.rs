/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::exec::Ticket;
use crate::job::{Job, JobOutput};
use crate::stream::Subscribe;
use ratatui::crossterm::event::Event;
use std::io;
use std::time::Instant;
use vandelay_migrate::flow::event::ApiEvent;

pub enum Msg {
    Input(Event),
    Done(Ticket, JobOutput),
    JobPanicked(Ticket),
    Tick(Instant),
    InputFailed(Box<io::Error>),
    Subscribed(u32, u64),
    Stream(u32, Box<ApiEvent>),
    StreamEnded(u32),
}

const _: () = assert!(size_of::<Msg>() <= 64);

pub enum Effect {
    Spawn(Ticket, Job),
    Subscribe(Box<Subscribe>),
    Quit,
}

#[derive(Default)]
pub struct Effects(Vec<Effect>);

impl Effects {
    pub fn push(&mut self, effect: Effect) {
        self.0.push(effect);
    }

    pub fn spawn(&mut self, ticket: Ticket, job: Job) {
        self.0.push(Effect::Spawn(ticket, job));
    }

    pub fn drain(&mut self) -> impl Iterator<Item = Effect> + '_ {
        self.0.drain(..)
    }
}
