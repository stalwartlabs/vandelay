/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use maud::{Markup, html};
use vandelay_migrate::flow::api::FinishStep;
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::view::Level;

use crate::render::RenderCtx;
use crate::render::icon::Icon;

pub fn render(rc: &RenderCtx<'_>, level: Level, msg: Msg, args: &[Arg]) -> Markup {
    html! {
        div class={ "notice " (class(level)) (transient(msg)) } role=(role(level))
            data-finish-warning=[finish_warning(msg).map(FinishStep::name)] {
            (icon(level))
            span {
                span class="visually-hidden" { (rc.text(level.label())) ": " }
                (rc.msg(msg, args))
            }
        }
    }
}

pub const fn class(level: Level) -> &'static str {
    match level {
        Level::Info => "info",
        Level::Warn => "warn",
        Level::Error => "error",
    }
}

const fn transient(msg: Msg) -> &'static str {
    match msg {
        Msg::UiActionAccepted => " started",
        _ => "",
    }
}

const fn finish_warning(msg: Msg) -> Option<FinishStep> {
    match msg {
        Msg::NoticeFinishArchives => Some(FinishStep::Archives),
        Msg::NoticeFinishVault | Msg::NoticeFinishVaultKeys => Some(FinishStep::Vault),
        _ => None,
    }
}

const fn role(level: Level) -> &'static str {
    match level {
        Level::Error => "alert",
        Level::Info | Level::Warn => "status",
    }
}

pub const fn icon(level: Level) -> Icon {
    match level {
        Level::Info => Icon::Info,
        Level::Warn => Icon::TriangleAlert,
        Level::Error => Icon::CircleAlert,
    }
}
