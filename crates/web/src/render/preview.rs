/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::iter;

use axum::response::Html;
use maud::{Markup, html};
use vandelay_engine::types::ObjectType;
use vandelay_migrate::flow::api::{AccountRef, ApiError, ApiErrorKind, Request};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::table::PageRef;
use vandelay_migrate::flow::view::Level;
use vandelay_migrate::flow::wire::ObjectKey;
use vandelay_migrate::jobs::AccountId;

use super::block::{Place, notice};
use super::layout;
use super::table::OUTER_AT_ONCE;
use super::{Ctx, RenderCtx};

const PAGE: u16 = 100;
const TILE: &str = "account-preview";
const TILE_TARGET: &str = "#account-preview";
const LATEST: &str = "#account-preview:replace";
const UNLESS_ASKED: &str = "#account-preview:drop";
const TITLE: &str = "account-preview-title";
const TEXT: &str = "account-preview-text";
const SUMMARY: &str = "summary";
const BUSY_RETRY: &str = "load delay:2s";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    target: Option<ObjectType>,
    page: u64,
}

impl View {
    pub fn parse(view: &str, page: &str) -> Option<View> {
        let target = match view == SUMMARY {
            true => None,
            false => Some(
                view.parse::<ObjectType>()
                    .ok()
                    .filter(|ty| ty.token() == view)?,
            ),
        };
        let view = View { target, page: 1 };
        let page = match view.paged() {
            true => page
                .parse::<u64>()
                .ok()
                .filter(|page| *page > 0)
                .unwrap_or(1),
            false => 1,
        };
        Some(View { page, ..view })
    }

    fn all() -> impl Iterator<Item = View> {
        iter::once(None)
            .chain(ObjectType::ALL.map(Some))
            .map(|target| View { target, page: 1 })
    }

    const fn paged(self) -> bool {
        matches!(self.target, Some(ty) if !matches!(ty, ObjectType::Mailbox | ObjectType::FileNode))
    }

    fn name(self) -> &'static str {
        self.target.map_or(SUMMARY, ObjectType::token)
    }

    fn label(self, rc: &RenderCtx<'_>) -> &'static str {
        self.target
            .map_or_else(|| rc.text(Msg::UiSummary), ObjectType::label)
    }

    const fn at(self, page: u64) -> View {
        View { page, ..self }
    }

    pub fn request(self, account: AccountId) -> Request {
        Request::Inspect {
            account: AccountRef::Id(account),
            target: self.target.map(ObjectKey),
            page: PageRef {
                offset: self.page.saturating_sub(1).saturating_mul(u64::from(PAGE)),
                size: PAGE,
            },
        }
    }

    pub fn url(self, rc: &RenderCtx<'_>, account: AccountId) -> String {
        match self.paged() {
            true => rc.url(format_args!(
                "accounts/{account}/inspect/{}?page={}",
                self.name(),
                self.page
            )),
            false => rc.url(format_args!("accounts/{account}/inspect/{}", self.name())),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Body<'a> {
    Text(&'a str),
    Failed(&'a ApiError),
}

#[derive(Debug, Clone, Copy)]
pub struct Shown<'a> {
    pub account: AccountId,
    pub view: View,
    pub body: Body<'a>,
}

pub fn links(rc: &RenderCtx<'_>, account: AccountId) -> Markup {
    section(rc, account, None)
}

pub fn tile(rc: &RenderCtx<'_>, shown: &Shown<'_>) -> Markup {
    section(rc, shown.account, Some(shown))
}

pub fn page(ctx: &Ctx<'_>, rc: &RenderCtx<'_>, shown: &Shown<'_>) -> Html<String> {
    let title = ctx.text(Msg::SummaryArchive);
    let back = Place::Account(shown.account).path(rc.project);
    let main = html! {
        h1 { (title) }
        p { a href=(back) { (rc.text(Msg::UiBack)) } }
        (tile(rc, shown))
    };
    layout::page(ctx, title, main)
}

fn section(rc: &RenderCtx<'_>, account: AccountId, shown: Option<&Shown<'_>>) -> Markup {
    let current = shown.map(|shown| shown.view.target);
    html! {
        section id=(TILE) class="tile" aria-labelledby=(TITLE) {
            h2 id=(TITLE) { (rc.text(Msg::SummaryArchive)) }
            nav class="form-actions" aria-labelledby=(TITLE) {
                @for view in View::all() {
                    @let href = view.url(rc, account);
                    a class="pill ghost" href=(href) hx-get=(href) hx-target=(TILE_TARGET)
                        hx-swap=(OUTER_AT_ONCE) hx-sync=(LATEST) aria-current=[(current == Some(view.target)).then_some("page")] {
                        (view.label(rc))
                    }
                }
            }
            @if let Some(shown) = shown {
                (body(rc, shown))
            }
        }
    }
}

fn body(rc: &RenderCtx<'_>, shown: &Shown<'_>) -> Markup {
    let view = shown.view;
    match shown.body {
        Body::Text(text) => html! {
            pre id=(TEXT) class="preview-text" tabindex="0" aria-label=(view.label(rc)) { (text) }
            @if view.paged() {
                (pager(rc, shown.account, view))
            }
        },
        Body::Failed(error) if error.kind == ApiErrorKind::Busy => {
            let retry = view.url(rc, shown.account);
            html! {
                (notice::render(rc, Level::Warn, error.msg, &error.args))
                div hidden hx-get=(retry) hx-trigger=(BUSY_RETRY) hx-target=(TILE_TARGET) hx-swap=(OUTER_AT_ONCE) hx-sync=(UNLESS_ASKED) {}
            }
        }
        Body::Failed(error) => notice::render(rc, Level::Error, error.msg, &error.args),
    }
}

fn pager(rc: &RenderCtx<'_>, account: AccountId, view: View) -> Markup {
    let next = view.at(view.page.saturating_add(1)).url(rc, account);
    html! {
        nav class="pager" aria-label=(view.label(rc)) {
            @if view.page > 1 {
                @let href = view.at(view.page - 1).url(rc, account);
                a class="pill ghost" rel="prev" href=(href) hx-get=(href) hx-target=(TILE_TARGET) hx-swap=(OUTER_AT_ONCE) hx-sync=(LATEST) {
                    (rc.text(Msg::UiPagePrev))
                }
            } @else {
                span class="pill ghost" role="link" tabindex="-1" aria-disabled="true" {
                    (rc.text(Msg::UiPagePrev))
                }
            }
            a class="pill ghost" rel="next" href=(next) hx-get=(next) hx-target=(TILE_TARGET) hx-swap=(OUTER_AT_ONCE) hx-sync=(LATEST) {
                (rc.text(Msg::UiPageNext))
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/render/preview/tests.rs"]
mod tests;
