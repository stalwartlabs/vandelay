/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use maud::{Markup, html};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::view::{Block, CheckRow, CheckStatus};

use crate::render::RenderCtx;
use crate::render::icon::Icon;

pub fn render(rc: &RenderCtx<'_>, rows: &[CheckRow]) -> Markup {
    html! {
        section class="tile checks" aria-label=(rc.text(Msg::UiChecks)) {
            (list(rc, rows, Rows::Checks))
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Rows {
    Checks,
    Probes,
}

impl Rows {
    const fn shown(self, status: CheckStatus) -> CheckStatus {
        match (self, status) {
            (Rows::Checks, status) | (Rows::Probes, status @ CheckStatus::Ok) => status,
            (Rows::Probes, _) => CheckStatus::Absent,
        }
    }

    const fn label(self, status: CheckStatus) -> Msg {
        match (self, status) {
            (Rows::Probes, CheckStatus::Absent) => Msg::CheckNoResult,
            (Rows::Checks | Rows::Probes, status) => label(status),
        }
    }
}

pub fn probe_log(block: &Block) -> Option<&[CheckRow]> {
    match block {
        Block::Checks { rows } if rows.first().is_some_and(|row| row.msg == Msg::DetectProbe) => {
            Some(rows)
        }
        _ => None,
    }
}

pub fn render_probe_log(rc: &RenderCtx<'_>, rows: &[CheckRow]) -> Markup {
    let found = rows
        .iter()
        .filter(|row| row.status == CheckStatus::Ok)
        .count();
    let counts = [
        Arg::Count(found as u64),
        Arg::Count((rows.len() - found) as u64),
    ];
    html! {
        section class="tile probe-log" aria-label=(rc.text(Msg::UiProbeLogTitle)) {
            details {
                summary {
                    h2 { (Icon::Radar) (rc.msg(Msg::UiProbeLog, &counts)) }
                    (Icon::ChevronDown)
                }
                (list(rc, rows, Rows::Probes))
            }
        }
    }
}

fn list(rc: &RenderCtx<'_>, rows: &[CheckRow], kind: Rows) -> Markup {
    html! {
        ul class="stage-list" {
            @for row in rows {
                @let status = kind.shown(row.status);
                li class={ "stage-row " (class(status)) } {
                    (icon(status))
                    span class="stage-text" {
                        span class="visually-hidden" { (rc.text(kind.label(status))) ": " }
                        (rc.msg(row.msg, &row.args))
                        @if let Some(why) = &row.why {
                            span class="why" { (why) }
                        }
                    }
                }
            }
        }
    }
}

const fn class(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Pending => "pending",
        CheckStatus::Ok => "ok",
        CheckStatus::Absent => "absent",
        CheckStatus::Warn => "warn",
        CheckStatus::Error => "error",
    }
}

const fn icon(status: CheckStatus) -> Icon {
    match status {
        CheckStatus::Pending => Icon::Hourglass,
        CheckStatus::Ok => Icon::CircleCheck,
        CheckStatus::Absent => Icon::CircleMinus,
        CheckStatus::Warn => Icon::TriangleAlert,
        CheckStatus::Error => Icon::CircleX,
    }
}

const fn label(status: CheckStatus) -> Msg {
    match status {
        CheckStatus::Pending => Msg::CheckPending,
        CheckStatus::Ok => Msg::CheckOk,
        CheckStatus::Absent => Msg::CheckAbsent,
        CheckStatus::Warn => Msg::CheckWarn,
        CheckStatus::Error => Msg::CheckError,
    }
}
