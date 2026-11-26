/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::sync::Arc;

use crossbeam_channel::Sender;

use crate::control::EventFilter;
use crate::flow::api::{Actor, ApiError, Request, Response};
use crate::flow::msg::Msg;
use crate::flow::session::Unsaved;
use crate::jobs::{AccountId, TaskOutcome};
use crate::plan::Plan;
use crate::preflight::report::Check;

use super::attempt::TapSender;
use super::hub::Subscription;
use super::mode::QuietStop;
use super::secrets::AskReply;

#[derive(Debug)]
pub enum Command {
    Request {
        actor: Actor,
        request: Box<Request>,
        reply: Sender<Response>,
    },
    Subscribe {
        filter: EventFilter,
        after: Option<u64>,
        reply: Sender<Subscription>,
    },
    Unsaved {
        actor: Actor,
        unsaved: Unsaved,
    },
    Stop,
    StopIfQuiet {
        reply: Sender<QuietStop>,
    },
    AccountChanged(AccountId),
    AskSecret {
        key: Box<str>,
        label: Msg,
        account: Option<AccountId>,
        plan: Arc<Plan>,
        run: u32,
        reply: AskReply,
    },
    TaskDone {
        run: u32,
        outcome: Box<TaskOutcome>,
    },
    InspectTap {
        run: u32,
        tap: TapSender,
    },
    PreflightDone {
        run: u32,
        error: Option<Box<ApiError>>,
    },
    TestDone {
        run: u32,
        result: Result<Vec<Check>, Box<ApiError>>,
    },
}
