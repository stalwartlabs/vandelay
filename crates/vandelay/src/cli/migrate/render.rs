/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use vandelay_engine::logging::LogLevel;
use vandelay_migrate::flow::api::{ApiError, ApiErrorKind};
use vandelay_migrate::flow::event::{ApiEvent, OutcomeView, RetryView};
use vandelay_migrate::flow::msg::{Locale, Msg};
use vandelay_migrate::flow::status::StatusDoc;
use vandelay_migrate::flow::view::{Block, CheckRow, CheckStatus, Datum, Issue, Level, StepView};
use vandelay_migrate::jobs::{JobState, SkipReason, TaskKind};

const RETRY_HINT: &str = "(Ctrl-C stops waiting; the retry stays queued)";
const NO_TEST_RESULT: &str = "the runner answered without a test result; run the test again";

pub(super) const LOCALE: Locale = Locale::En;

pub(super) fn error(out: &mut String, error: &ApiError) {
    error_text(out, error);
    out.push('\n');
}

fn error_text(out: &mut String, error: &ApiError) {
    if let Some(field) = error.field {
        out.push_str(field.spec().key);
        out.push_str(": ");
    }
    error.msg.append(LOCALE, &error.args, out);
}

pub(super) fn warnings(out: &mut String, warnings: &[Box<str>]) {
    for warning in warnings {
        out.push_str("warning: ");
        out.push_str(warning);
        out.push('\n');
    }
}

pub(super) fn issue(out: &mut String, issue: &Issue) {
    out.push_str(match issue.level {
        Level::Error => "error: ",
        Level::Warn => "warning: ",
        Level::Info => "note: ",
    });
    if let Some(field) = issue.field {
        let _ = write!(out, "--{}: ", field.spec().flag);
    }
    issue.msg.append(LOCALE, &issue.args, out);
    out.push('\n');
}

pub(super) fn apply_warnings(out: &mut String, view: &StepView) {
    view.issues
        .iter()
        .filter(|warning| warning.msg == Msg::IssueApplyWarning)
        .for_each(|warning| issue(out, warning));
}

pub(super) fn step(out: &mut String, view: &StepView) {
    view.title.append(LOCALE, &[], out);
    out.push('\n');
    for block in &view.blocks {
        match block {
            Block::Fields { fields, .. } => {
                for field in fields {
                    let spec = field.id.spec();
                    let _ = write!(out, "  --{} ", spec.flag);
                    let _ = field.value.write_cli(spec.kind, out);
                    out.push('\n');
                }
            }
            Block::Guide { guide } => {
                let _ = writeln!(out, "  guide: vandelay migrate guide {guide}");
            }
            _ => {}
        }
    }
    view.issues.iter().for_each(|found| issue(out, found));
    if !view.cli.is_empty() {
        out.push_str(&view.cli);
        out.push('\n');
    }
}

pub(super) fn check(out: &mut String, row: &CheckRow) {
    out.push_str(match row.status {
        CheckStatus::Pending => "  .. ",
        CheckStatus::Ok => "  ok ",
        CheckStatus::Absent => "  no ",
        CheckStatus::Warn => "  -- ",
        CheckStatus::Error => "  !! ",
    });
    row.msg.append(LOCALE, &row.args, out);
    if let Some(why) = &row.why {
        out.push_str(": ");
        out.push_str(why);
    }
    out.push('\n');
}

pub(super) fn test(out: &mut String, view: &StepView) -> bool {
    let Some(rows) = view.blocks.iter().rev().find_map(|block| match block {
        Block::Checks { rows } => Some(rows),
        _ => None,
    }) else {
        out.push_str(NO_TEST_RESULT);
        out.push('\n');
        return false;
    };
    rows.iter().for_each(|row| check(out, row));
    rows.iter().all(|row| row.status != CheckStatus::Error)
}

pub(super) fn preflight(out: &mut String, view: &StepView, since: OffsetDateTime) {
    let fresh = view.blocks.iter().any(|block| {
        matches!(block, Block::Summary { rows } if rows.iter().any(|row| {
            row.label == Msg::SummaryPreflightAt
                && matches!(row.value, Datum::Time(at) if at >= since)
        }))
    });
    if !fresh {
        return;
    }
    for block in &view.blocks {
        if let Block::Checks { rows } = block {
            rows.iter().for_each(|row| check(out, row));
        }
    }
    detection(out, view);
}

pub(super) fn detection(out: &mut String, view: &StepView) {
    for block in &view.blocks {
        match block {
            Block::Summary { rows } => {
                for row in rows {
                    row.label.append(LOCALE, &[], out);
                    out.push_str(": ");
                    datum(out, &row.value);
                    out.push('\n');
                }
            }
            Block::Notice {
                msg: notice, args, ..
            } => {
                out.push_str("note: ");
                notice.append(LOCALE, args, out);
                out.push('\n');
            }
            _ => {}
        }
    }
    view.issues.iter().for_each(|found| issue(out, found));
}

fn datum(out: &mut String, value: &Datum) {
    let _ = match value {
        Datum::Text(text) => {
            out.push_str(text);
            Ok(())
        }
        Datum::Count(n) | Datum::Bytes(n) | Datum::Seconds(n) => write!(out, "{n}"),
        Datum::Time(at) => match at.format(&Rfc3339) {
            Ok(text) => {
                out.push_str(&text);
                Ok(())
            }
            Err(_) => write!(out, "{at}"),
        },
        Datum::Msg { msg: text, args } => {
            text.append(LOCALE, args, out);
            Ok(())
        }
        Datum::Absent => {
            out.push('-');
            Ok(())
        }
    };
}

pub(super) fn status(out: &mut String, doc: &StatusDoc) {
    match &doc.runner {
        Some(runner) => {
            let _ = writeln!(out, "runner: running (pid {})", runner.pid);
        }
        None => out.push_str("runner: not running\n"),
    }
    let mut unselected = 0_usize;
    for account in &doc.accounts {
        if !account.waits_for_operator()
            && matches!(
                account.state,
                JobState::Discovered
                    | JobState::Skipped {
                        reason: SkipReason::Operator
                    }
            )
        {
            unselected += 1;
            continue;
        }
        let _ = write!(
            out,
            "{} {} {}",
            account.id,
            account.address,
            account.state.name()
        );
        if account.hold.paused {
            out.push_str(" paused");
        }
        if account.hold.decision.is_some() {
            out.push_str(" decision-pending");
        }
        if let Some(failure) = &account.failure {
            let _ = write!(out, " failed: {}", failure.text);
        }
        out.push('\n');
    }
    match unselected {
        0 => {}
        1 => out.push_str("1 account not selected (status --json lists it)\n"),
        _ => {
            let _ = writeln!(
                out,
                "{unselected} accounts not selected (status --json lists them)"
            );
        }
    }
    for domain in &doc.domains {
        let mx = match domain.mx_confirmed_at {
            Some(_) => "confirmed",
            None => "pending",
        };
        let _ = writeln!(out, "domain {} mx {mx}", domain.source);
    }
}

fn retried(out: &mut String, outcome: &OutcomeView, retry: &RetryView) {
    out.push_str(task_noun(retry.kind));
    let failed = outcome
        .counts
        .iter()
        .fold(0u64, |sum, view| sum.saturating_add(view.counts.failed));
    match &outcome.error {
        Some(error) if failed == 0 || error.kind != ApiErrorKind::Partial => {
            out.push_str(" failed: ");
            error_text(out, error);
        }
        _ if failed == 1 => out.push_str(" failed (1 object)"),
        _ if failed > 1 => {
            let _ = write!(out, " failed ({failed} objects)");
        }
        _ => out.push_str(" failed"),
    }
    let at = retry.at.to_utc();
    let _ = writeln!(
        out,
        "; retry {} of {} at {:02}:{:02} UTC {RETRY_HINT}",
        retry.number,
        retry.of,
        at.hour(),
        at.minute()
    );
}

const fn task_noun(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::Discover => "discovery",
        TaskKind::Preflight => "pre-flight",
        TaskKind::Archive => "archiving",
        TaskKind::Export { .. } => "export",
        TaskKind::Provision => "provisioning",
        TaskKind::Switch => "switch",
        TaskKind::CatchUp => "catch-up",
        TaskKind::Verify { .. } => "verification",
        TaskKind::Finish { .. } => "finish",
    }
}

pub(super) fn event(out: &mut String, event: &ApiEvent) {
    match event {
        ApiEvent::Account { id, state, .. } => {
            let _ = writeln!(out, "account {id}: {}", state.name());
        }
        ApiEvent::Log {
            account,
            level,
            text,
            ..
        } => {
            if *level == LogLevel::Warn {
                out.push_str("warning: ");
            }
            if let Some(account) = account {
                let _ = write!(out, "account {account}: ");
            }
            out.push_str(text);
            out.push('\n');
        }
        ApiEvent::Finished {
            id, task, outcome, ..
        } => match (&outcome.retry, &outcome.error) {
            (Some(retry), _) => {
                if let Some(account) = id {
                    let _ = write!(out, "account {account}: ");
                }
                retried(out, outcome, retry);
            }
            (None, Some(failed)) => {
                let _ = write!(out, "task {task} failed: ");
                error(out, failed);
            }
            (None, None) => {
                let _ = writeln!(out, "task {task} finished");
            }
        },
        ApiEvent::PreflightDone {
            error: Some(failed),
            ..
        } => {
            out.push_str("pre-flight failed: ");
            error(out, failed);
        }
        _ => {}
    }
}
