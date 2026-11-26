/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use axum::response::Html;
use maud::{Markup, html};
use vandelay_migrate::flow::id::DownloadKind;
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::view::{DownloadTarget, DownloadView, Level};
use vandelay_migrate::secrets::password::EXPORT_PASSPHRASE_MIN_CHARS;

use super::actions::{ACCOUNT_FIELD, STEP_FIELD, SURE_FIELD};
use super::notice::{class, icon};
use super::{Place, csrf};
use crate::render::confirm::YES;
use crate::render::icon::Icon;
use crate::render::{Ctx, RenderCtx, layout};

pub const LATEST_REPORT: &str = "latest";
const DOWNLOADS_TITLE: &str = "downloads-title";
pub const BASE_DN_FIELD: &str = "base_dn";
pub const PASSPHRASE_FIELD: &str = "passphrase";
pub const REPEAT_FIELD: &str = "repeat";
const BASE_DN_INPUT: &str = "download-base-dn";
const PASSPHRASE_INPUT: &str = "download-passphrase";
const REPEAT_INPUT: &str = "download-repeat";
const PASSPHRASE_HELP: &str = "download-passphrase-help";
const WARNED_TITLE: &str = "download-warned-title";

#[derive(Debug, Clone, Copy)]
pub struct Warned<'a> {
    pub place: Option<Place>,
    pub kind: DownloadKind,
    pub base_dn: &'a str,
    pub warnings: &'a [Box<str>],
}

#[derive(Debug, Clone, Copy)]
enum Ask<'a> {
    First { about: &'a str },
    Again { base_dn: &'a str },
}

pub fn render(rc: &RenderCtx<'_>, place: Place, items: &[DownloadView]) -> Markup {
    html! {
        section class="tile downloads" aria-labelledby=(DOWNLOADS_TITLE) {
            h2 id=(DOWNLOADS_TITLE) { (Icon::Download) (rc.text(Msg::UiDownloads)) }
            ul class="download-list" {
                @for (i, item) in items.iter().enumerate() {
                    (download(rc, place, i, item))
                }
            }
        }
    }
}

pub fn warned(ctx: &Ctx<'_>, rc: &RenderCtx<'_>, warned: &Warned<'_>) -> Html<String> {
    let title = rc.text(warned.kind.label());
    let back = warned.place.map(|place| place.path(rc.project));
    let level = Level::Warn;
    let main = html! {
        section class="tile" aria-labelledby=(WARNED_TITLE) {
            h1 id=(WARNED_TITLE) { (title) }
            div class={ "notice " (class(level)) } {
                (icon(level))
                div {
                    span class="visually-hidden" { (rc.text(level.label())) ": " }
                    ul class="confirm-about" {
                        @for warning in warned.warnings {
                            li { (warning) }
                        }
                    }
                }
            }
            @if let Some(form) = form(rc, warned.place, warned.kind, Ask::Again { base_dn: warned.base_dn }) {
                (form)
            }
            @if let Some(back) = back {
                p class="form-actions" {
                    a class="pill secondary" href=(back) { (rc.text(Msg::UiCancel)) }
                }
            }
        }
    };
    layout::page(ctx, title, main)
}

fn download(rc: &RenderCtx<'_>, place: Place, index: usize, item: &DownloadView) -> Markup {
    let (label, url, name) = match item.target {
        DownloadTarget::File(kind) => (
            kind.label(),
            rc.url(format_args!("downloads/{}", kind.name())),
            kind.name(),
        ),
        DownloadTarget::Report(format) => (
            format.label(),
            rc.url(format_args!("reports/{LATEST_REPORT}.{}", format.name())),
            format.name(),
        ),
    };
    let reason = item.reason.filter(|_| !item.enabled);
    let reason_id = reason.map(|_| {
        let mut id = String::with_capacity(16);
        let _ = write!(id, "dl-{index}-reason");
        id
    });
    let asked = match item.target {
        DownloadTarget::File(kind) if item.enabled => {
            let mut about = String::with_capacity(16);
            let _ = write!(about, "dl-{index}-ask");
            form(rc, Some(place), kind, Ask::First { about: &about }).map(|form| (about, form))
        }
        DownloadTarget::File(_) | DownloadTarget::Report(_) => None,
    };
    html! {
        li data-download=(name) {
            @if let Some((about, asked)) = asked {
                details class="download-ask" {
                    summary id=(about) class="pill secondary" { (Icon::Download) (rc.text(label)) (Icon::ChevronDown) }
                    (asked)
                }
            } @else if item.enabled {
                a class="pill secondary" href=(url) download { (Icon::Download) (rc.text(label)) }
            } @else {
                span class="pill secondary" aria-disabled="true" aria-describedby=[reason_id.as_deref()] { (Icon::Download) (rc.text(label)) }
                @if let (Some(reason), Some(id)) = (reason, &reason_id) {
                    span class="help" id=(id) { (rc.text(reason)) }
                }
            }
        }
    }
}

pub const fn form_method(kind: DownloadKind) -> Option<&'static str> {
    match kind {
        DownloadKind::UsersLdif => Some("get"),
        DownloadKind::TemporaryPasswords => Some("post"),
        DownloadKind::Plan
        | DownloadKind::UsersCsv
        | DownloadKind::UsersJson
        | DownloadKind::Audit => None,
    }
}

fn form(
    rc: &RenderCtx<'_>,
    place: Option<Place>,
    kind: DownloadKind,
    ask: Ask<'_>,
) -> Option<Markup> {
    let method = form_method(kind)?;
    let url = rc.url(format_args!("downloads/{}", kind.name()));
    let (button, again, about) = match ask {
        Ask::First { about } => (Msg::UiDownload, None, Some(about)),
        Ask::Again { base_dn } => (Msg::ActionContinueAnyway, Some(base_dn), None),
    };
    Some(html! {
        form class="stack-form download-form" method=(method) action=(url) {
            @if kind == DownloadKind::TemporaryPasswords {
                (csrf(rc))
            }
            @if let Some(place) = place {
                input type="hidden" name=(STEP_FIELD) value=(place.step().name());
                @if let Some(account) = place.account() {
                    input type="hidden" name=(ACCOUNT_FIELD) value=(account);
                }
            }
            @if again.is_some() {
                input type="hidden" name=(SURE_FIELD) value=(YES);
            }
            @if kind == DownloadKind::UsersLdif {
                div class="field-row" {
                    label for=(BASE_DN_INPUT) { (rc.text(Msg::UiBaseDn)) }
                    input type="text" id=(BASE_DN_INPUT) name=(BASE_DN_FIELD) value=[again] spellcheck="false" autocomplete="off" required;
                }
            } @else {
                div class="field-row" {
                    label for=(PASSPHRASE_INPUT) { (rc.text(Msg::UiPassphrase)) }
                    input type="password" id=(PASSPHRASE_INPUT) name=(PASSPHRASE_FIELD) autocomplete="new-password" aria-describedby=(PASSPHRASE_HELP) minlength=(EXPORT_PASSPHRASE_MIN_CHARS) required;
                }
                div class="field-row" {
                    label for=(REPEAT_INPUT) { (rc.text(Msg::UiPassphraseRepeat)) }
                    input type="password" id=(REPEAT_INPUT) name=(REPEAT_FIELD) autocomplete="new-password" minlength=(EXPORT_PASSPHRASE_MIN_CHARS) required;
                }
                p class="help" id=(PASSPHRASE_HELP) {
                    (rc.msg(Msg::UiExportPassphraseHelp, &[Arg::Count(EXPORT_PASSPHRASE_MIN_CHARS as u64)]))
                }
            }
            button class="pill secondary" type="submit" aria-describedby=[about] { (rc.text(button)) }
        }
    })
}
