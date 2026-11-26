/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::time::Instant;

use vandelay_migrate::flow::api::{Actor, ApiError, ApiErrorKind, Request};
use vandelay_migrate::flow::backend::Backend;
use vandelay_migrate::flow::id::TableId;
use vandelay_migrate::flow::msg::Msg as FlowMsg;
use vandelay_migrate::flow::table::{SelectBy, TableQuery};

use super::runner::{Dialog, IN_USE, RECONNECTING, STARTING};
use super::{App, Screen};
use crate::exec::Slot;
use crate::hold::Hold;
use crate::job::Job;
use crate::msg::Effects;
use crate::screens::dialog::bulk::Bulk;
use crate::text::LOCALE;
use crate::theme::Level;
use crate::widgets::table::NEEDS_RUNNER;

const NOT_SELECTED: &str = "selection not changed; press again";
const SELECT_AFTER_UNLOCK: &str =
    "changing the selection needs the project's runner; press again once it runs";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum TableEmbed {
    #[default]
    Allowed,
    RunnerGone,
    Declined,
}

impl TableEmbed {
    pub(super) fn runner_gone(&mut self) {
        if *self == TableEmbed::Allowed {
            *self = TableEmbed::RunnerGone;
        }
    }

    pub(super) fn navigated(&mut self) {
        if *self == TableEmbed::RunnerGone {
            *self = TableEmbed::Allowed;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableRead {
    Runner,
    Direct,
}

impl TableRead {
    fn job(
        self,
        backend: &Arc<Backend>,
        actor: &Arc<Actor>,
        table: TableId,
        query: TableQuery,
    ) -> Job {
        let backend = Arc::clone(backend);
        let actor = Arc::clone(actor);
        match self {
            TableRead::Runner => Job::Request {
                backend,
                actor,
                request: Box::new(Request::Query { table, query }),
            },
            TableRead::Direct => Job::Read {
                backend,
                actor,
                table,
                query,
            },
        }
    }
}

impl App {
    pub(super) fn pump(&mut self, fx: &mut Effects, now: Instant) {
        if self.dialog.is_some() || self.leaving.is_some() || self.embedding {
            self.drop_selects(now);
            if !self.queries_under_dialog() {
                return;
            }
        }
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        let (read, limit) = match project.hold() {
            Hold::Free(_) if self.table_embed == TableEmbed::Allowed => (TableRead::Runner, 1),
            Hold::Free(_) | Hold::Held => (TableRead::Direct, usize::MAX),
            Hold::Attached { .. } | Hold::Embedded => (TableRead::Runner, usize::MAX),
        };
        let backend = Arc::clone(project.backend());
        let Some(step) = project.step_mut() else {
            return;
        };
        let mut bulk = None;
        for table in step.tables_mut().iter_mut().take(limit) {
            let id = table.id();
            if let Some(by) = table.take_select() {
                let address = table.address_of(&by);
                match Bulk::new(id, by, table.total(), address) {
                    Ok(asked) => bulk = Some(asked),
                    Err(by) => {
                        let ticket = self.slots.start(Slot::Select);
                        fx.spawn(ticket, select_job(&backend, &self.actor, id, by));
                    }
                }
            }
            for (slot, query) in [
                (Slot::Table(id), table.next_query()),
                (Slot::Count(id), table.next_count()),
            ] {
                if let Some(query) = query {
                    let ticket = self.slots.start(slot);
                    fx.spawn(ticket, read.job(&backend, &self.actor, id, query));
                }
            }
        }
        if let Some(bulk) = bulk {
            self.dialog = Some(Dialog::Bulk(bulk));
            self.keyboard.until_settled();
        }
    }

    fn queries_under_dialog(&self) -> bool {
        self.leaving.is_none()
            && !self.embedding
            && matches!(self.dialog, Some(Dialog::Prompt(_)))
            && matches!(&self.screen, Screen::Project(project) if project.hold().runs())
    }

    fn drop_selects(&mut self, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        let Some(step) = project.step_mut() else {
            return;
        };
        let mut dropped = false;
        for table in step.tables_mut() {
            dropped |= table.take_select().is_some();
        }
        if dropped {
            let why = if self.embedding {
                STARTING
            } else {
                NOT_SELECTED
            };
            self.flash.set(Level::Warn, why, now);
        }
    }

    pub(super) fn send_select(&mut self, table: TableId, by: SelectBy, fx: &mut Effects) {
        let Screen::Project(project) = &self.screen else {
            return;
        };
        let ticket = self.slots.start(Slot::Select);
        fx.spawn(
            ticket,
            select_job(project.backend(), &self.actor, table, by),
        );
    }

    pub(super) fn table_failed(
        &mut self,
        id: TableId,
        error: &ApiError,
        fx: &mut Effects,
        now: Instant,
    ) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        match (project.hold(), error.msg, error.kind) {
            (Hold::Free(_), FlowMsg::ErrorNeedsRunner, _)
                if project.step().is_some_and(|step| step.loads_on_focus(id)) =>
            {
                if let Some(table) = project.step_mut().and_then(|step| step.table_mut(id)) {
                    table.park();
                }
            }
            (Hold::Free(vault), FlowMsg::ErrorNeedsRunner, _) => {
                project.table_failed(id, NEEDS_RUNNER);
                if self.table_embed == TableEmbed::Allowed {
                    self.start_embed(vault, fx, now);
                }
            }
            (_, FlowMsg::ErrorNeedsRunner, _) | (_, _, ApiErrorKind::Busy) => {
                project.table_failed(id, IN_USE);
            }
            _ => {
                let out = error.msg.render(LOCALE, &error.args);
                project.table_failed(id, out);
            }
        }
    }

    pub(super) fn select_needs_runner(&mut self, fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &self.screen else {
            return;
        };
        match project.hold() {
            Hold::Free(vault) => {
                self.flash.set(Level::Info, SELECT_AFTER_UNLOCK, now);
                self.start_embed(vault, fx, now);
            }
            Hold::Held | Hold::Attached { .. } | Hold::Embedded => {
                self.flash.set(Level::Warn, IN_USE, now);
            }
        }
    }

    pub(super) fn table_lost(&mut self, slot: Slot, now: Instant) {
        match (slot, &mut self.screen) {
            (Slot::Table(id), Screen::Project(project)) => project.table_failed(id, RECONNECTING),
            _ => self.flash.set(Level::Warn, RECONNECTING, now),
        }
    }
}

fn select_job(backend: &Arc<Backend>, actor: &Arc<Actor>, table: TableId, by: SelectBy) -> Job {
    Job::Request {
        backend: Arc::clone(backend),
        actor: Arc::clone(actor),
        request: Box::new(Request::Select { table, by }),
    }
}
