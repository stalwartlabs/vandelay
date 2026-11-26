/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use vandelay_engine::logging::LogLevel;
use vandelay_engine::sync::RunOutcome;

use crate::jobs::{AccountId, Failure, Hold, JobState, TaskId, TaskKind};

use super::api::ApiError;
use super::msg::Msg;
use super::pending::{RunnerState, Totals};
use super::wire::{LogLevelDef, PhaseView, TypeCountsView, TypeKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressView {
    pub ty: TypeKey,
    pub done: u64,
    pub total: Option<u64>,
    pub bytes: u64,
}

impl ProgressView {
    pub fn is_milestone(&self) -> bool {
        self.done == 0 || self.total.is_some_and(|total| self.done >= total)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeView {
    pub counts: Vec<TypeCountsView>,
    pub error: Option<ApiError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryView {
    pub kind: TaskKind,
    pub number: u16,
    pub of: u16,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

impl OutcomeView {
    pub fn from_outcome(outcome: &RunOutcome) -> OutcomeView {
        OutcomeView {
            counts: outcome
                .summary
                .per_type
                .iter()
                .map(|(ty, counts)| TypeCountsView {
                    ty: TypeKey(*ty),
                    counts: counts.clone(),
                })
                .collect(),
            error: outcome.error.as_ref().map(ApiError::from),
            retry: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PromptKind {
    DeviceCode {
        url: Box<str>,
        code: Box<str>,
        expires_in: u64,
        message: Option<Box<str>>,
    },
    Secret {
        key: Box<str>,
        label: Msg,
    },
    Unlock,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptView {
    pub id: u64,
    pub account: Option<AccountId>,
    pub address: Option<Box<str>>,
    pub kind: PromptKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AlertKind {
    Throttled { host: Box<str>, wait: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Delivery {
    Droppable,
    Required,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ApiEvent {
    Account {
        seq: u64,
        id: AccountId,
        state: JobState,
        hold: Box<Hold>,
        failure: Option<Box<Failure>>,
        phase: Option<PhaseView>,
    },
    Progress {
        seq: u64,
        id: AccountId,
        progress: ProgressView,
    },
    Finished {
        seq: u64,
        id: Option<AccountId>,
        task: TaskId,
        outcome: Box<OutcomeView>,
    },
    PreflightDone {
        seq: u64,
        error: Option<Box<ApiError>>,
    },
    Totals {
        seq: u64,
        totals: Box<Totals>,
    },
    Log {
        seq: u64,
        account: Option<AccountId>,
        #[serde(with = "LogLevelDef")]
        level: LogLevel,
        text: Box<str>,
    },
    Prompt {
        seq: u64,
        prompt: Box<PromptView>,
    },
    PromptClosed {
        seq: u64,
        id: u64,
    },
    Alert {
        seq: u64,
        account: AccountId,
        alert: Box<AlertKind>,
    },
    Runner {
        seq: u64,
        state: RunnerState,
    },
    Resync {
        seq: u64,
    },
}

const _: () = assert!(size_of::<ApiEvent>() <= 72);

impl ApiEvent {
    pub fn seq(&self) -> u64 {
        match *self {
            ApiEvent::Account { seq, .. }
            | ApiEvent::Progress { seq, .. }
            | ApiEvent::Finished { seq, .. }
            | ApiEvent::PreflightDone { seq, .. }
            | ApiEvent::Totals { seq, .. }
            | ApiEvent::Log { seq, .. }
            | ApiEvent::Prompt { seq, .. }
            | ApiEvent::PromptClosed { seq, .. }
            | ApiEvent::Alert { seq, .. }
            | ApiEvent::Runner { seq, .. }
            | ApiEvent::Resync { seq } => seq,
        }
    }

    pub fn delivery(&self) -> Delivery {
        match self {
            ApiEvent::Progress { progress, .. } if progress.is_milestone() => Delivery::Required,
            ApiEvent::Progress { .. } | ApiEvent::Totals { .. } | ApiEvent::Log { .. } => {
                Delivery::Droppable
            }
            ApiEvent::Account { .. }
            | ApiEvent::Finished { .. }
            | ApiEvent::PreflightDone { .. }
            | ApiEvent::Prompt { .. }
            | ApiEvent::PromptClosed { .. }
            | ApiEvent::Alert { .. }
            | ApiEvent::Runner { .. }
            | ApiEvent::Resync { .. } => Delivery::Required,
        }
    }
}
