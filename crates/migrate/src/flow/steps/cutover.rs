/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::num::NonZeroU16;

use crate::plan::value::Retired;
use crate::plan::{Advanced, CutoverMode, CutoverPlan, DeltaSchedule, LogLevel, Plan, Span};

use crate::flow::error::FieldError;
use crate::flow::fields::FieldId;
use crate::flow::msg::Msg;
use crate::flow::value::{ChoiceSpec, Value};
use crate::flow::view::{Issue, Level};

impl Plan {
    pub(crate) fn proxy_mode_issue(&self, issues: &mut Vec<Issue>) {
        if let Err(issue) = self.cutover_proxy() {
            issues.push(Issue {
                level: Level::Warn,
                ..Issue::from_plan(&issue)
            });
        }
    }
}

pub const LOG_LEVELS: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: "normal",
        label: Msg::LogNormal,
    },
    ChoiceSpec {
        name: "verbose",
        label: Msg::LogVerbose,
    },
    ChoiceSpec {
        name: "protocol",
        label: Msg::LogProtocol,
    },
    ChoiceSpec {
        name: "wire",
        label: Msg::LogWire,
    },
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CutoverDraft {
    pub mode: Option<CutoverMode>,
    pub auto_switch: Option<bool>,
    pub hold_logins: Option<Span>,
    pub max_delta_age: Option<Span>,
    pub sweep_lead: Option<Span>,
    pub parallel_accounts: Option<NonZeroU16>,
    pub deltas: Option<DeltaSchedule>,
    pub catch_up: Option<DeltaSchedule>,
    pub threads: Option<NonZeroU16>,
    pub runner_idle: Option<Span>,
    pub max_retries: Option<u32>,
    pub log_level: Option<LogLevel>,
    pub rediscover: Option<bool>,
}

impl CutoverDraft {
    pub fn from_plan(plan: &Plan) -> CutoverDraft {
        let cutover = &plan.cutover;
        let advanced = &plan.advanced;
        CutoverDraft {
            mode: Some(cutover.mode),
            auto_switch: Some(cutover.auto_switch),
            hold_logins: Some(cutover.hold_logins),
            max_delta_age: Some(cutover.max_delta_age),
            sweep_lead: cutover.sweep_lead,
            parallel_accounts: Some(cutover.parallel_accounts),
            deltas: Some(cutover.deltas),
            catch_up: Some(cutover.catch_up),
            threads: Some(advanced.threads),
            runner_idle: Some(advanced.runner_idle),
            max_retries: Some(advanced.max_retries),
            log_level: Some(advanced.log_level),
            rediscover: Some(advanced.rediscover),
        }
    }

    fn mode_or_default(&self) -> CutoverMode {
        self.mode.unwrap_or_default()
    }

    pub fn proxy_mode(&self) -> bool {
        self.mode_or_default() == CutoverMode::Proxy
    }

    pub fn domain_mode(&self) -> bool {
        self.mode_or_default() == CutoverMode::Domain
    }

    pub fn switches(&self) -> bool {
        self.mode_or_default() != CutoverMode::None
    }

    pub fn fill_defaults(&mut self) {
        let cutover = CutoverPlan::default();
        let advanced = Advanced::default();
        self.mode.get_or_insert(cutover.mode);
        self.auto_switch.get_or_insert(cutover.auto_switch);
        self.hold_logins.get_or_insert(cutover.hold_logins);
        self.max_delta_age.get_or_insert(cutover.max_delta_age);
        self.parallel_accounts
            .get_or_insert(cutover.parallel_accounts);
        self.deltas.get_or_insert(cutover.deltas);
        self.catch_up.get_or_insert(cutover.catch_up);
        self.threads.get_or_insert(advanced.threads);
        self.runner_idle.get_or_insert(advanced.runner_idle);
        self.max_retries.get_or_insert(advanced.max_retries);
        self.log_level.get_or_insert(advanced.log_level);
        self.rediscover.get_or_insert(advanced.rediscover);
    }

    pub fn build_into(self, plan: &mut Plan) -> Result<(), FieldId> {
        plan.cutover = CutoverPlan {
            mode: self.mode.ok_or(FieldId::CutoverMode)?,
            auto_switch: self.auto_switch.unwrap_or(plan.cutover.auto_switch),
            hold_logins: self.hold_logins.unwrap_or(plan.cutover.hold_logins),
            max_unmapped: Retired::default(),
            max_delta_age: self.max_delta_age.unwrap_or(plan.cutover.max_delta_age),
            sweep_lead: if self.domain_mode() {
                self.sweep_lead
            } else {
                plan.cutover.sweep_lead
            },
            parallel_accounts: self
                .parallel_accounts
                .ok_or(FieldId::CutoverParallelAccounts)?,
            deltas: self.deltas.ok_or(FieldId::CutoverDeltas)?,
            catch_up: self.catch_up.unwrap_or(plan.cutover.catch_up),
        };
        plan.advanced = Advanced {
            threads: self.threads.ok_or(FieldId::AdvancedThreads)?,
            runner_idle: self.runner_idle.ok_or(FieldId::AdvancedRunnerIdle)?,
            max_retries: self.max_retries.ok_or(FieldId::AdvancedMaxRetries)?,
            log_level: self.log_level.ok_or(FieldId::AdvancedLogLevel)?,
            rediscover: self.rediscover.unwrap_or(plan.advanced.rediscover),
        };
        Ok(())
    }

    pub fn check(plan: &Plan, issues: &mut Vec<Issue>) {
        plan.proxy_mode_issue(issues);
    }

    pub fn show_count(count: &NonZeroU16) -> Value {
        Value::Number(count.get().into())
    }

    pub fn parse_count(value: &Value) -> Result<NonZeroU16, FieldError> {
        value
            .to_number::<u16>()
            .and_then(|count| NonZeroU16::new(count).ok_or(FieldError::Invalid))
    }
}
