/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use axum::response::Html;
use maud::{Markup, html};
use vandelay_engine::logging::LogLevel;
use vandelay_migrate::flow::api::{ApiError, LogLine};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::{Datum, Level};
use vandelay_migrate::jobs::AccountId;

use super::block::summary::datum;
use super::block::{Place, notice};
use super::layout::{self, LIVE};
use super::table::OUTER_AT_ONCE;
use super::{Ctx, RenderCtx};

const TILE: &str = "account-log";
pub const TILE_TARGET: &str = "#account-log";
const TITLE: &str = "account-log-title";
const LINES: &str = "account-log-lines";
const MORE: &str = "account-log-more";
const NEXT: &str = "account-log-next";
const APPEND_AT_ONCE: &str = "beforeend settle:0ms";

#[derive(Debug, Clone, Copy)]
pub struct Tail<'a> {
    pub account: AccountId,
    pub lines: &'a [LogLine],
    pub after: u64,
    pub next: u64,
    pub error: Option<&'a ApiError>,
}

impl Tail<'_> {
    fn ended(&self) -> bool {
        self.lines.is_empty() && self.next <= self.after && self.error.is_none()
    }
}

pub fn url(rc: &RenderCtx<'_>, account: AccountId, after: u64) -> String {
    rc.url(format_args!("accounts/{account}/log?after={after}"))
}

pub fn lazy(rc: &RenderCtx<'_>, account: AccountId) -> Markup {
    let url = url(rc, account, 0);
    html! {
        section id=(TILE) class="tile" aria-labelledby=(TITLE) {
            h2 id=(TITLE) { (rc.text(Msg::UiLog)) }
            p { a href=(url) { (rc.text(Msg::UiLog)) } }
            div hidden hx-get=(url) hx-trigger="load" hx-target=(TILE_TARGET) hx-swap=(OUTER_AT_ONCE) {}
        }
    }
}

pub fn page(ctx: &Ctx<'_>, rc: &RenderCtx<'_>, tail: &Tail<'_>) -> Html<String> {
    let title = ctx.text(Msg::UiLog);
    let back = Place::Account(tail.account).path(rc.project);
    let main = html! {
        h1 { (title) }
        p { a href=(back) { (rc.text(Msg::UiBack)) } }
        (tile(rc, tail))
    };
    layout::page(ctx, title, main)
}

pub fn tile(rc: &RenderCtx<'_>, tail: &Tail<'_>) -> Markup {
    html! {
        section id=(TILE) class="tile" aria-labelledby=(TITLE) {
            h2 id=(TITLE) { (rc.text(Msg::UiLog)) }
            ol id=(LINES) class="log-lines mono" {
                (lines(rc, tail.lines))
            }
            (more(rc, tail, None))
        }
    }
}

pub fn appended(rc: &RenderCtx<'_>, tail: &Tail<'_>) -> Markup {
    html! {
        (lines(rc, tail.lines))
        (more(rc, tail, Some("outerHTML")))
        @if tail.ended() {
            div hx-swap-oob={ "innerHTML:#" (LIVE) } {
                p { (rc.text(Msg::UiLogEmpty)) }
            }
        }
    }
}

fn lines(rc: &RenderCtx<'_>, lines: &[LogLine]) -> Markup {
    html! {
        @for line in lines {
            li value=(line.seq) {
                (datum(rc, &Datum::Time(line.at)))
                " "
                span class=(level_class(line.level)) { (line.level.as_str()) }
                " "
                span class="log-text" { (line.text) }
            }
        }
    }
}

fn more(rc: &RenderCtx<'_>, tail: &Tail<'_>, oob: Option<&str>) -> Markup {
    let url = url(rc, tail.account, tail.next);
    html! {
        div id=(MORE) class="form-actions" hx-swap-oob=[oob] {
            @if let Some(error) = tail.error {
                (notice::render(rc, Level::Error, error.msg, &error.args))
            } @else if tail.ended() {
                p class="help" { (rc.text(Msg::UiLogEmpty)) }
            }
            a id=(NEXT) class="pill secondary" href=(url) hx-get=(url) hx-target={ "#" (LINES) }
                hx-swap=(APPEND_AT_ONCE) hx-sync="this:drop" {
                (rc.text(Msg::UiLogMore))
            }
        }
    }
}

const fn level_class(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Warn => "badge warn",
        LogLevel::Error => "badge error",
        LogLevel::Info
        | LogLevel::Progress
        | LogLevel::Note
        | LogLevel::Notice
        | LogLevel::Wire => "badge",
    }
}
