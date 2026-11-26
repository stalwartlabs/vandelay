/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use vandelay_engine::net::http::LoggedUrl;

use crate::plan::{Plan, PlanIssue, PlanIssues, Span};

const UNCONFIRMED: &str = " is the detected value of a server other than the endpoints you set; \
     save again to confirm it, or run detect again";

use super::api::ApiError;
use super::detect::Found;
use super::error::{FieldError, FlowError};
use super::fields::{FieldId, StepDraft};
use super::id::StepId;
use super::msg::{Arg, Msg};
use super::steps::SourceDraft;
use super::value::{FieldEdit, Value};
use super::view::{Issue, Level};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    Issues(Vec<Issue>),
    Unconfirmed {
        issues: Vec<Issue>,
        fields: Vec<FieldId>,
    },
    Refused(FlowError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub detected: Vec<FieldId>,
    pub warnings: Vec<Issue>,
}

impl Issue {
    pub fn apply_warning(text: Box<str>) -> Issue {
        Issue {
            field: None,
            level: Level::Warn,
            msg: Msg::IssueApplyWarning,
            args: Box::new([Arg::Text(text)]),
        }
    }

    pub fn unconfirmed(field: FieldId, value: &Value) -> Issue {
        let shown = match value {
            Value::Text(text) => LoggedUrl(text).to_string(),
            _ => String::new(),
        };
        let mut text = String::with_capacity(UNCONFIRMED.len() + field.key().len() + shown.len());
        let _ = write!(text, "{}: {shown}{UNCONFIRMED}", field.key());
        Issue {
            field: Some(field),
            level: Level::Error,
            msg: Msg::IssueApplyWarning,
            args: Box::new([Arg::Text(text.into_boxed_str())]),
        }
    }

    pub fn from_flow(error: &FlowError) -> Issue {
        let error = ApiError::from(error);
        Issue {
            field: error.field,
            level: Level::Error,
            msg: error.msg,
            args: error.args,
        }
    }

    pub fn from_plan(issue: &PlanIssue) -> Issue {
        let range = |field, min: i64, max: i64| {
            Issue::from_flow(&FlowError::Field {
                field,
                error: FieldError::OutOfRange { min, max },
            })
        };
        let required = |field| {
            Issue::from_flow(&FlowError::Field {
                field,
                error: FieldError::Required,
            })
        };
        let error = |field: Option<FieldId>, msg, args| Issue {
            field,
            level: Level::Error,
            msg,
            args,
        };
        let pin = |field: &str, msg| {
            let field = pin_field(field);
            error(
                field,
                msg,
                field
                    .into_iter()
                    .map(|field| Arg::Msg(field.spec().label))
                    .collect(),
            )
        };
        match issue {
            PlanIssue::MissingTarget => required(FieldId::TargetUrl),
            PlanIssue::MissingSource => required(FieldId::SourceSystem),
            PlanIssue::PinWithoutTls { field } => pin(field, Msg::IssuePinNeedsHttps),
            PlanIssue::PinWithoutHost { field } => pin(field, Msg::IssuePinNeedsHost),
            PlanIssue::ProxyModeWithoutProxy => error(
                Some(FieldId::CutoverMode),
                Msg::IssueProxyModeNeedsProxy,
                Box::new([Arg::Msg(Msg::FieldCutoverMode)]),
            ),
            PlanIssue::HoldLoginsTooLong { max, .. } => {
                range(FieldId::CutoverHoldLogins, 0, span_secs(*max))
            }
            PlanIssue::RunnerIdleTooShort { min, .. } => range(
                FieldId::AdvancedRunnerIdle,
                span_secs(*min),
                span_secs(Span::MAX),
            ),
            PlanIssue::TooManyThreads { max, .. } => {
                range(FieldId::AdvancedThreads, 1, i64::from(*max))
            }
            PlanIssue::TempPasswordLength { min, max, .. } => range(
                FieldId::ProvisioningTempPasswordLength,
                i64::from(*min),
                i64::from(*max),
            ),
            PlanIssue::DuplicateOverride { address } => error(
                None,
                Msg::IssueDuplicateOverride,
                Box::new([Arg::Text(address.clone())]),
            ),
            PlanIssue::CredentialsInUrl { field } => match FieldId::from_key(field.as_bytes()) {
                Some(field) => Issue::from_flow(&FlowError::Field {
                    field,
                    error: FieldError::UrlCredentials,
                }),
                None => error(
                    None,
                    Msg::FieldUrlCredentials,
                    Box::new([Arg::Text((*field).into())]),
                ),
            },
            PlanIssue::CleartextToPinnedHost { host, .. } => error(
                Some(FieldId::SourceCleartext),
                Msg::IssuePinnedHostNeedsTls,
                Box::new([
                    Arg::Msg(Msg::FieldSourceCleartext),
                    Arg::Text(host.clone()),
                    Arg::Msg(Msg::CleartextForbid),
                ]),
            ),
            PlanIssue::ProxyAdminNotHttps => error(
                Some(FieldId::ProxyUrl),
                Msg::IssuePinNeedsHttps,
                Box::new([Arg::Msg(Msg::FieldProxyUrl)]),
            ),
            PlanIssue::UrlWithoutHost { field } => error(
                Some(*field),
                Msg::IssuePinNeedsHost,
                Box::new([Arg::Msg(field.spec().label)]),
            ),
            PlanIssue::NextcloudOffHost => error(
                Some(FieldId::SourceNextcloud),
                Msg::IssueNextcloudOffHost,
                Box::new([Arg::Msg(Msg::FieldSourceNextcloud)]),
            ),
            PlanIssue::ZimbraMailUrl => error(
                Some(FieldId::SourceZimbraMail),
                Msg::IssueZimbraMailUrl,
                Box::new([Arg::Msg(Msg::FieldSourceZimbraMail)]),
            ),
            PlanIssue::EwsNotHttps => error(
                Some(FieldId::SourceEws),
                Msg::IssuePinNeedsHttps,
                Box::new([Arg::Msg(Msg::FieldSourceEws)]),
            ),
            PlanIssue::DirectoryUrl => error(
                Some(FieldId::SourceLdapUrl),
                Msg::IssueDirectoryUrl,
                Box::new([Arg::Msg(Msg::FieldSourceLdapUrl)]),
            ),
            PlanIssue::DirectoryBase => Issue::from_flow(&FlowError::Field {
                field: FieldId::SourceLdapBase,
                error: FieldError::Required,
            }),
            PlanIssue::SelectionOutOfScope { field, .. } => error(
                Some(*field),
                Msg::IssueStepNotInScope,
                Box::new([Arg::Msg(field.spec().label)]),
            ),
            PlanIssue::SelectionAllWithCsv => error(
                Some(FieldId::SelectionCsv),
                Msg::IssueSelectionAllWithCsv,
                Box::new([
                    Arg::Msg(Msg::FieldSelectionAll),
                    Arg::Msg(Msg::FieldSelectionCsv),
                ]),
            ),
            PlanIssue::UserLoginOutOfScope => error(
                Some(FieldId::SourceUserAddress),
                Msg::IssueStepNotInScope,
                Box::new([Arg::Msg(Msg::FieldSourceUserAddress)]),
            ),
            PlanIssue::FolderRegex { field, error: why } => {
                match FieldId::from_key(field.as_bytes()) {
                    Some(field) => Issue::from_flow(&FlowError::Field {
                        field,
                        error: why.clone(),
                    }),
                    None => match why {
                        FieldError::Regex(reason) => error(
                            None,
                            Msg::FieldRegex,
                            Box::new([Arg::Text(field.clone()), Arg::Text(reason.clone())]),
                        ),
                        FieldError::RegexComma => error(
                            None,
                            Msg::FieldRegexComma,
                            Box::new([Arg::Text(field.clone())]),
                        ),
                        _ => error(
                            None,
                            Msg::FieldInvalid,
                            Box::new([Arg::Text(field.clone())]),
                        ),
                    },
                }
            }
            PlanIssue::OverrideTargetWithAccount { address } => error(
                Some(FieldId::TargetAccountName),
                Msg::IssueOverrideTargetWithAccount,
                Box::new([Arg::Text(address.clone())]),
            ),
        }
    }
}

fn pin_field(field: &str) -> Option<FieldId> {
    hashify::map!(
        field.as_bytes(),
        FieldId,
        "target.tls" => FieldId::TargetTlsPin,
        "proxy.tls" => FieldId::ProxyTlsPin,
        "source.tls" => FieldId::SourceTlsPin,
    )
    .copied()
}

fn span_secs(span: Span) -> i64 {
    i64::try_from(span.secs()).unwrap_or(i64::MAX)
}

impl StepDraft {
    pub fn apply(
        plan: &mut Plan,
        step: StepId,
        detected: &[Found],
        edits: Vec<FieldEdit>,
    ) -> Result<Applied, Rejected> {
        let mut issues = Vec::new();
        let Some(mut draft) = StepDraft::from_plan(step, plan) else {
            issues.extend(edits.iter().map(|edit| {
                Issue::from_flow(&FlowError::WrongStep {
                    field: edit.field,
                    step,
                })
            }));
            return if issues.is_empty() {
                Ok(Applied::default())
            } else {
                Err(Rejected::Issues(issues))
            };
        };
        let system = match &draft {
            StepDraft::SourceAccess(source) => source.system,
            _ => None,
        };
        let mut applied = Applied::default();
        let mut touched = Vec::with_capacity(edits.len());
        let mut edited = Vec::with_capacity(edits.len());
        let mut changed = Vec::with_capacity(edits.len());
        let mut echoed = Vec::new();
        for FieldEdit { field, value } in edits {
            if field.spec().step != step {
                touched.push(field);
                issues.push(Issue::from_flow(&FlowError::WrongStep { field, step }));
                continue;
            }
            let accepted = match field.spec().kind.accept(value) {
                Ok(value)
                    if !draft.is_set(field)
                        && draft.takes_detected(field)
                        && detected.iter().any(|found| found.echoes(field, &value)) =>
                {
                    echoed.push((field, value));
                    continue;
                }
                accepted => accepted,
            };
            touched.push(field);
            let result = match accepted {
                Ok(value) => {
                    if value != Value::Absent {
                        edited.push(field);
                        if draft.get(field) != value {
                            changed.push(field);
                        }
                    }
                    draft.set(field, &value)
                }
                Err(error) => Err(FlowError::Field { field, error }),
            };
            if let Err(error) = result {
                issues.push(Issue::from_flow(&error));
            }
        }
        if let StepDraft::SourceAccess(source) = &mut draft {
            source.forget_defaults_of(system, &edited);
        }
        if draft.agrees_with(detected) {
            for found in detected {
                if !touched.contains(&found.field) && draft.fill_detected(found) {
                    applied.detected.push(found.field);
                }
            }
        }
        draft.fill_defaults();
        let mut unconfirmed = Vec::new();
        for (field, value) in echoed {
            if !draft.is_set(field) && draft.visible(field) {
                issues.push(Issue::unconfirmed(field, &value));
                unconfirmed.push(field);
            }
        }
        for spec in FieldId::of_step(step) {
            if draft.visible(spec.id) {
                if draft.requires(spec.id)
                    && !draft.is_set(spec.id)
                    && !unconfirmed.contains(&spec.id)
                {
                    issues.push(Issue::from_flow(&FlowError::Field {
                        field: spec.id,
                        error: FieldError::Required,
                    }));
                }
            } else if changed.contains(&spec.id) {
                issues.push(Issue::from_flow(&FlowError::NotVisible(spec.id)));
            } else {
                draft.set(spec.id, &Value::Absent).ok();
            }
        }
        applied.detected.retain(|field| draft.is_set(*field));
        if let StepDraft::Start(start) = &draft
            && start.changes_scope(plan)
        {
            return Err(Rejected::Refused(FlowError::ScopeFixed));
        }
        if !unconfirmed.is_empty() {
            return Err(Rejected::Unconfirmed {
                issues,
                fields: unconfirmed,
            });
        }
        if !issues.is_empty() {
            return Err(Rejected::Issues(issues));
        }
        let mut candidate = plan.clone();
        if let Err(error) = draft.build_into(&mut candidate) {
            return Err(Rejected::Issues(vec![Issue::from_flow(&error)]));
        }
        SourceDraft::keep_absent_defaults(plan, &mut candidate, &touched);
        if let Err(PlanIssues(found)) = candidate.validate() {
            applied.warnings.extend(found.iter().map(Issue::from_plan));
        }
        StepDraft::check(step, &candidate, &mut applied.warnings);
        if applied
            .warnings
            .iter()
            .any(|issue| issue.level == Level::Error)
        {
            return Err(Rejected::Issues(applied.warnings));
        }
        *plan = candidate;
        Ok(applied)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/edit/tests.rs"]
mod tests;
