/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod block;
pub mod confirm;
pub mod icon;
pub mod layout;
pub mod log;
pub mod login;
pub mod preview;
pub mod prompt;
pub mod start;
pub mod step;
pub mod table;

use std::fmt::{self, Write};

use axum::http::HeaderMap;
use vandelay_migrate::flow::fields::FieldId;
use vandelay_migrate::flow::msg::{Arg, Locale, Msg};

use crate::app::App;
use crate::assets::Assets;
use crate::cookie::Theme;

#[derive(Debug, Clone, Copy)]
pub struct Ctx<'a> {
    pub locale: Locale,
    pub theme: Theme,
    pub assets: &'a Assets,
    pub csrf: Option<&'a str>,
    pub path: &'a str,
    pub live: Option<&'a str>,
}

impl<'a> Ctx<'a> {
    pub fn anonymous(app: &'a App, headers: &HeaderMap) -> Ctx<'a> {
        Ctx {
            locale: Locale::En,
            theme: Theme::of(headers),
            assets: &app.assets,
            csrf: None,
            path: "/",
            live: None,
        }
    }

    pub fn authed(app: &'a App, headers: &HeaderMap, csrf: &'a str, path: &'a str) -> Ctx<'a> {
        Ctx {
            csrf: Some(csrf),
            path,
            ..Ctx::anonymous(app, headers)
        }
    }

    pub const fn following(self, project: &'a str) -> Ctx<'a> {
        Ctx {
            live: Some(project),
            ..self
        }
    }

    pub const fn text(&self, msg: Msg) -> &'static str {
        msg.text(self.locale)
    }

    pub fn msg(&self, msg: Msg, args: &[Arg]) -> String {
        msg.render(self.locale, args)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RenderCtx<'a> {
    pub locale: Locale,
    pub csrf: &'a str,
    pub project: &'a str,
    pub focus: Option<FieldId>,
}

impl<'a> RenderCtx<'a> {
    pub const fn new(csrf: &'a str, project: &'a str) -> RenderCtx<'a> {
        RenderCtx {
            locale: Locale::En,
            csrf,
            project,
            focus: None,
        }
    }

    pub fn of_ctx(ctx: &Ctx<'a>, project: &'a str) -> RenderCtx<'a> {
        RenderCtx {
            locale: ctx.locale,
            csrf: ctx.csrf.unwrap_or_default(),
            project,
            focus: None,
        }
    }

    pub const fn focused(self, focus: Option<FieldId>) -> RenderCtx<'a> {
        RenderCtx { focus, ..self }
    }

    pub const fn text(&self, msg: Msg) -> &'static str {
        msg.text(self.locale)
    }

    pub fn msg(&self, msg: Msg, args: &[Arg]) -> String {
        msg.render(self.locale, args)
    }

    pub fn url(&self, rest: fmt::Arguments<'_>) -> String {
        let mut out = String::with_capacity(4 + self.project.len() + 32);
        let _ = write!(out, "/p/{}/{rest}", self.project);
        out
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/render/tests.rs"]
mod tests;
