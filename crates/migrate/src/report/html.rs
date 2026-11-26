/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write as _};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use time::{OffsetDateTime, UtcOffset};

use super::document::{AccountReport, ConflictRow, LossRow, Report, Times, VerifyRecord};
use crate::flow::msg::{Arg, Locale, Msg};
use crate::jobs::{
    CheckFailure, CheckFailures, CheckNames, CopyPhase, Decision, Failure, Hold, NotChecked,
    TypeIssues, Verdict, VerifyRow,
};

const HEAD: &str = "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n";
const STYLE: &str = "<style>\n\
:root{color-scheme:light dark;--fg:#1d1d1f;--bg:#fff;--muted:#6e6e73;--line:#d2d2d7;--head:#f5f5f7;--bad:#b3261e}\n\
@media (prefers-color-scheme:dark){:root{--fg:#f5f5f7;--bg:#161618;--muted:#a1a1a6;--line:#3a3a3c;--head:#1f1f22;--bad:#f2b8b5}}\n\
body{margin:0 auto;max-width:72rem;padding:1.5rem 1rem;font:15px/1.5 system-ui,sans-serif;color:var(--fg);background:var(--bg)}\n\
h1{font-size:1.6rem;margin:0 0 1rem}h2{font-size:1.25rem;margin:2rem 0 .5rem}h3{font-size:1.05rem;margin:1.5rem 0 .25rem;overflow-wrap:anywhere}\n\
dl{display:grid;grid-template-columns:max-content 1fr;gap:.15rem 1rem;margin:.5rem 0}dt{color:var(--muted)}dd{margin:0;overflow-wrap:anywhere}\n\
.scroll{overflow-x:auto}table{border-collapse:collapse;margin:.5rem 0;font-variant-numeric:tabular-nums}\n\
th,td{border:1px solid var(--line);padding:.25rem .5rem;text-align:left;vertical-align:top}th{background:var(--head)}\n\
td.n{text-align:right}.bad{color:var(--bad)}.muted{color:var(--muted)}ul{margin:.25rem 0;padding-left:1.25rem}\n\
code{font:13px/1.4 ui-monospace,monospace;overflow-wrap:anywhere}\n\
</style>\n</head>\n<body>\n";
const ACCOUNT_RESERVE: usize = 1024;
const TAIL: &str = "</body>\n</html>\n";
const NONE: &str = "<p class=\"muted\">None.</p>\n";
const COPY_COLUMNS: &str = "<tr><th>Type</th><th>Created</th><th>Fetched</th><th>Updated</th>\
<th>Deleted</th><th>Skipped</th><th>Failed</th><th>Late old</th><th>Archived</th></tr>\n";

struct Text<'a>(&'a str);

impl fmt::Display for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for piece in self.0.split_inclusive(['&', '<', '>', '"', '\'']) {
            let mut chars = piece.chars();
            let escaped = match chars.next_back() {
                Some('&') => "&amp;",
                Some('<') => "&lt;",
                Some('>') => "&gt;",
                Some('"') => "&quot;",
                Some('\'') => "&#39;",
                _ => {
                    f.write_str(piece)?;
                    continue;
                }
            };
            f.write_str(chars.as_str())?;
            f.write_str(escaped)?;
        }
        Ok(())
    }
}

struct Utc(OffsetDateTime);

impl fmt::Display for Utc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = self.0.to_offset(UtcOffset::UTC);
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            at.year(),
            u8::from(at.month()),
            at.day(),
            at.hour(),
            at.minute(),
            at.second()
        )
    }
}

impl Report {
    pub fn write_html(&self, name: &str, out: &mut String) {
        out.reserve(HEAD.len() + STYLE.len() + self.accounts.len().saturating_mul(ACCOUNT_RESERVE));
        out.push_str(HEAD);
        let _ = write!(
            out,
            "<title>Migration report: {}</title>\n{STYLE}<h1>Migration report</h1>\n<dl>\n\
             <dt>Project</dt><dd>{} <span class=\"muted\">(id {})</span></dd>\n<dt>Generated</dt><dd>{}</dd>\n\
             <dt>vandelay</dt><dd>{}</dd>\n<dt>Scope</dt><dd>{}</dd>\n<dt>Cutover</dt><dd>{}</dd>\n</dl>\n",
            Text(name),
            Text(name),
            Text(&self.project),
            Utc(self.generated_at),
            Text(self.vandelay),
            self.scope.as_str(),
            self.cutover,
        );
        out.push_str("<h2>Accounts by state</h2>\n");
        if self.accounts_by_state.is_empty() {
            out.push_str(NONE);
        } else {
            out.push_str("<table>\n<tr><th>State</th><th>Accounts</th></tr>\n");
            for (state, count) in &self.accounts_by_state {
                let _ = writeln!(out, "<tr><td>{state}</td><td class=\"n\">{count}</td></tr>");
            }
            out.push_str("</table>\n");
        }
        out.push_str("<h2>Accounts</h2>\n");
        if self.accounts.is_empty() {
            out.push_str(NONE);
        } else {
            out.push_str(
                "<div class=\"scroll\"><table>\n<tr><th>Address</th><th>Target</th><th>Kind</th>\
                 <th>State</th><th>Password</th><th>Verify</th><th>Failed tasks</th><th>Losses</th></tr>\n",
            );
            for (index, account) in self.accounts.iter().enumerate() {
                account.write_row(index, out);
            }
            out.push_str("</table></div>\n<h2>Account details</h2>\n");
            for (index, account) in self.accounts.iter().enumerate() {
                account.write_details(index, out);
            }
        }
        out.push_str("<h2>Inventory losses</h2>\n");
        LossRow::write_table(&self.losses, out);
        out.push_str("<h2>Unresolved conflicts</h2>\n");
        ConflictRow::write_table(&self.conflicts, out);
        out.push_str(TAIL);
    }
}

impl AccountReport {
    fn write_row(&self, index: usize, out: &mut String) {
        let _ = write!(
            out,
            "<tr><td><a href=\"#a{index}\">{}</a>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>",
            Text(&self.address),
            if self.disabled {
                " <span class=\"muted\">(disabled)</span>"
            } else {
                ""
            },
            Text(&self.target),
            Text(&self.kind),
            self.state,
            self.password.map_or("", |password| password.name()),
        );
        if let Some(verify) = &self.verify {
            let _ = write!(out, "{}", Text(verify.verdict()));
        }
        let _ = writeln!(
            out,
            "</td><td class=\"n\">{}</td><td class=\"n\">{}</td></tr>",
            self.failed_tasks.len(),
            self.losses.len()
        );
    }

    fn write_details(&self, index: usize, out: &mut String) {
        let _ = write!(
            out,
            "<h3 id=\"a{index}\">{}</h3>\n<dl>\n<dt>Target</dt><dd>{}</dd>\n<dt>State</dt><dd>{}</dd>\n",
            Text(&self.address),
            Text(&self.target),
            self.state,
        );
        if let Some(failure) = &self.failure {
            failure.write_html(out);
        }
        self.hold.write_html(out);
        self.times.write(out);
        if let Some(verify) = &self.verify {
            let _ = write!(out, "<dt>Verify</dt><dd>{}", Text(verify.verdict()));
            if let Some(at) = verify.at {
                let _ = write!(out, " at {}", Utc(at));
            }
            if let Some(reason) = verify.reason {
                let _ = write!(out, ": {}", Text(reason));
            }
            if let Some(detail) = &verify.detail {
                write_checks(detail, out);
            }
            out.push_str("</dd>\n");
        }
        out.push_str("</dl>\n");
        for (title, phase) in [("Import", &self.import), ("Export", &self.export)] {
            if let Some(phase) = phase {
                phase.write_html(title, out);
            }
        }
        if !self.failed_tasks.is_empty() {
            out.push_str("<p>Failed tasks</p>\n<ul>\n");
            for task in &self.failed_tasks {
                let _ = write!(out, "<li class=\"bad\">{}", task.kind.name());
                if let Some(kind) = &task.error_kind {
                    let _ = write!(out, " {}", Text(kind));
                }
                if let Some(text) = &task.error_text {
                    let _ = write!(out, ": {}", Text(text));
                }
                out.push_str("</li>\n");
            }
            out.push_str("</ul>\n");
        }
        if !self.losses.is_empty() {
            out.push_str("<p>Losses</p>\n");
            LossRow::write_table(&self.losses, out);
        }
    }
}

impl Times {
    fn write(&self, out: &mut String) {
        for (title, at) in [
            ("Switch started", self.switch_started_at),
            ("Boundary", self.boundary_at),
            ("Last import", self.last_import_at),
            ("Last delta", self.last_delta_at),
        ] {
            if let Some(at) = at {
                let _ = writeln!(out, "<dt>{title}</dt><dd>{}</dd>", Utc(at));
            }
        }
        if let Some(note) = self.last_import_note {
            let _ = writeln!(out, "<dt>Last import</dt><dd>{}</dd>", Text(note));
        }
    }
}

impl VerifyRecord {
    fn verdict(&self) -> &str {
        Verdict::parse(&self.verdict)
            .map_or(&self.verdict, |verdict| verdict.label().text(Locale::En))
    }
}

fn write_checks(detail: &Value, out: &mut String) {
    let failed = listed::<CheckFailure>(detail, "failedChecks");
    if !failed.is_empty() {
        write_listed(Msg::VerifyChecksFailed, CheckFailures(&failed), out);
    }
    let types = listed::<VerifyRow>(detail, "types");
    if types.iter().any(VerifyRow::has_issue) {
        write_listed(Msg::VerifyTypeIssues, TypeIssues(&types), out);
    }
    let names = listed::<NotChecked>(detail, "notChecked");
    if !names.is_empty() {
        write_listed(Msg::VerifyNotChecked, CheckNames(&names), out);
    }
}

fn listed<T: DeserializeOwned>(detail: &Value, key: &str) -> Vec<T> {
    detail
        .get(key)
        .and_then(|list| Vec::deserialize(list).ok())
        .unwrap_or_default()
}

fn write_listed(msg: Msg, list: impl fmt::Display, out: &mut String) {
    let mut line = String::new();
    msg.append(Locale::En, &[Arg::Text(list.to_string().into())], &mut line);
    let _ = write!(out, "<br>{}", Text(&line));
}

impl Failure {
    fn write_html(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "<dt>Failure</dt><dd class=\"bad\">{} {}: {} ({} attempts)</dd>",
            self.during.name(),
            self.kind,
            Text(&self.text),
            self.attempts,
        );
    }
}

impl Hold {
    fn write_html(&self, out: &mut String) {
        let mut sep = "<dt>Hold</dt><dd>";
        if self.paused {
            out.push_str(sep);
            out.push_str("paused");
            sep = ", ";
        }
        if let Some(suspension) = self.suspended {
            let _ = write!(
                out,
                "{sep}suspended until {} ({})",
                Utc(suspension.until),
                suspension.reason
            );
            sep = ", ";
        }
        if self.source_gone {
            out.push_str(sep);
            out.push_str("source gone");
            sep = ", ";
        }
        if let Some(decision) = self.decision {
            out.push_str(sep);
            match decision {
                Decision::PartialExport { failed } => {
                    let _ = write!(
                        out,
                        "waiting for a decision: {failed} items failed to export"
                    );
                }
                Decision::StepFailed => {
                    out.push_str("waiting for a decision: a switch step failed")
                }
                Decision::VerifyFailed => out.push_str("verify failed"),
            }
            sep = ", ";
        }
        if sep == ", " {
            out.push_str("</dd>\n");
        }
    }
}

impl CopyPhase {
    fn write_html(&self, title: &str, out: &mut String) {
        let _ = writeln!(
            out,
            "<p>{title} (retries {}, rate-limit waits {})</p>",
            self.retries, self.retry_after_sleeps
        );
        if self.types.is_empty() {
            out.push_str(NONE);
            return;
        }
        out.push_str("<div class=\"scroll\"><table>\n");
        out.push_str(COPY_COLUMNS);
        for row in &self.types {
            let _ = write!(
                out,
                "<tr><td>{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td>\
                 <td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td><td class=\"n\">",
                row.ty.token(),
                row.created,
                row.fetched,
                row.updated,
                row.deleted,
                row.skipped,
                row.failed,
                row.late_old,
            );
            if let Some(archived) = row.archived {
                let _ = write!(out, "{archived}");
            }
            out.push_str("</td></tr>\n");
        }
        out.push_str("</table></div>\n");
    }
}

impl LossRow {
    fn write_table(losses: &[Self], out: &mut String) {
        if losses.is_empty() {
            out.push_str(NONE);
            return;
        }
        out.push_str(
            "<div class=\"scroll\"><table>\n<tr><th>Category</th><th>Detail</th><th>At</th></tr>\n",
        );
        for loss in losses {
            let _ = writeln!(
                out,
                "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
                Text(&loss.category),
                Text(&loss.detail),
                Utc(loss.at),
            );
        }
        out.push_str("</table></div>\n");
    }
}

impl ConflictRow {
    fn write_table(conflicts: &[Self], out: &mut String) {
        if conflicts.is_empty() {
            out.push_str(NONE);
            return;
        }
        out.push_str(
            "<div class=\"scroll\"><table>\n<tr><th>Kind</th><th>Key</th><th>Reason</th><th>Detail</th><th>At</th></tr>\n",
        );
        for conflict in conflicts {
            let _ = writeln!(
                out,
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                Text(&conflict.kind),
                Text(&conflict.key),
                Text(&conflict.reason),
                Text(conflict.detail.as_deref().unwrap_or_default()),
                Utc(conflict.at),
            );
        }
        out.push_str("</table></div>\n");
    }
}
