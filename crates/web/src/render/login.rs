/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use axum::response::Html;
use maud::html;
use vandelay_migrate::flow::msg::Msg;

use super::icon::Icon;
use super::{Ctx, layout};

const PATH: &str = "/login";

pub fn page(ctx: &Ctx<'_>, password: bool, error: Option<Msg>) -> Html<String> {
    let ctx = &Ctx { path: PATH, ..*ctx };
    let title = ctx.text(Msg::UiLoginTitle);
    let main = html! {
        section class="tile narrow" aria-labelledby="login-title" {
            span class="page-icon" { (Icon::LogIn) }
            h1 id="login-title" { (title) }
            @if let Some(error) = error {
                p class="notice error" id="login-error" {
                    (Icon::CircleAlert)
                    span { (ctx.text(error)) }
                }
            }
            form id="token-login" class="field-grid" method="post" action="/login" {
                div class="field-row" {
                    label for="token" { (ctx.text(Msg::UiLoginToken)) }
                    input id="token" name="token" type="password" autocomplete="off"
                        spellcheck="false" aria-describedby="token-help"
                        aria-invalid=[error.map(|_| "true")];
                    span class="help" id="token-help" { (ctx.text(Msg::UiLoginTokenHelp)) }
                }
                @if password {
                    div class="field-row" {
                        label for="password" { (ctx.text(Msg::UiLoginPassword)) }
                        input id="password" name="password" type="password" autocomplete="current-password";
                    }
                }
                div class="form-actions" {
                    button class="pill primary" type="submit" { (ctx.text(Msg::UiSignIn)) }
                }
            }
        }
    };
    layout::page(ctx, title, main)
}
