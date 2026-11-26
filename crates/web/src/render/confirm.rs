/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use axum::response::Html;
use maud::{Markup, html};
use vandelay_migrate::flow::msg::{Arg, Msg};

use super::block::actions::{CONFIRM_FIELD, SURE_FIELD};
use super::block::{DIALOG_SYNC, csrf};
use super::table::OUTER_AT_ONCE;
use super::{Ctx, RenderCtx, layout};

const TITLE: &str = "confirm-title";
const INPUT: &str = "confirm-input";
const FORM: &str = "confirm-form";
const ABOUT: &str = "confirm-about";
pub const YES: &str = "yes";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Count(u32),
    Yes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Posting {
    Htmx,
    Page,
}

#[derive(Debug)]
pub struct Confirm<'a> {
    pub url: &'a str,
    pub target: &'a str,
    pub title: &'a str,
    pub ask: Ask,
    pub about: &'a [String],
    pub fields: &'a [(&'static str, String)],
    pub back: &'a str,
}

pub fn dialog(rc: &RenderCtx<'_>, confirm: &Confirm<'_>) -> Markup {
    html! {
        dialog class="dialog" data-confirm aria-labelledby=(TITLE)
            aria-describedby=[(!confirm.about.is_empty()).then_some(ABOUT)] {
            h2 id=(TITLE) { (confirm.title) }
            (about(confirm.about))
            (form(rc, confirm, Posting::Htmx))
            div class="form-actions" {
                form method="dialog" class="inline-form" {
                    button class="pill secondary" type="submit" autofocus[confirm.ask == Ask::Yes] { (rc.text(Msg::UiCancel)) }
                }
                (submit(rc))
            }
        }
    }
}

pub fn page(ctx: &Ctx<'_>, rc: &RenderCtx<'_>, confirm: &Confirm<'_>) -> Html<String> {
    let main = html! {
        section class="tile" aria-labelledby=(TITLE) {
            h1 id=(TITLE) { (confirm.title) }
            (about(confirm.about))
            (form(rc, confirm, Posting::Page))
            p class="form-actions" {
                a class="pill secondary" href=(confirm.back) { (rc.text(Msg::UiCancel)) }
                (submit(rc))
            }
        }
    };
    layout::page(ctx, confirm.title, main)
}

fn about(lines: &[String]) -> Markup {
    html! {
        @if !lines.is_empty() {
            ul id=(ABOUT) class="confirm-about" {
                @for line in lines {
                    li { (line) }
                }
            }
        }
    }
}

fn submit(rc: &RenderCtx<'_>) -> Markup {
    html! {
        button class="pill danger" type="submit" form=(FORM) { (rc.text(Msg::UiConfirm)) }
    }
}

fn form(rc: &RenderCtx<'_>, confirm: &Confirm<'_>, posting: Posting) -> Markup {
    let url = confirm.url;
    let htmx = posting == Posting::Htmx;
    html! {
        form id=(FORM) class="stack-form" method="post" action=(url)
            hx-post=[htmx.then_some(url)] hx-target=[htmx.then_some(confirm.target)] hx-swap=[htmx.then_some(OUTER_AT_ONCE)]
            hx-sync=[htmx.then_some(DIALOG_SYNC)] {
            (csrf(rc))
            @for (key, value) in confirm.fields {
                input type="hidden" name=(*key) value=(value);
            }
            @match confirm.ask {
                Ask::Count(count) => {
                    div class="field-row" {
                        label for=(INPUT) { (rc.msg(Msg::UiConfirmCount, &[Arg::Count(u64::from(count))])) }
                        input type="text" id=(INPUT) name=(CONFIRM_FIELD) inputmode="numeric" autocomplete="off" spellcheck="false" required autofocus;
                    }
                }
                Ask::Yes => {
                    input type="hidden" name=(SURE_FIELD) value=(YES);
                }
            }
        }
    }
}

pub fn sure(value: &str) -> bool {
    value == YES
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/render/confirm/tests.rs"]
mod tests;
