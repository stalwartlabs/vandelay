/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use axum::response::Html;
use maud::{DOCTYPE, Markup, html};
use vandelay_migrate::flow::msg::Msg;

use crate::assets::AssetId;
use crate::cookie::Theme;
use crate::guard::CSRF_FIELD;

use super::Ctx;
use super::icon::{Icon, LogoMark};
use super::prompt::{ALERT_EVENT, END_EVENT, LIVE_EVENT, PROMPT_EVENT, PROMPTS, RESYNC_EVENT};

pub const HTMX_CONFIG: &str = r#"{"includeIndicatorStyles":false,"allowEval":false,"allowScriptTags":false,"selfRequestsOnly":true,"historyCacheSize":0,"refreshOnHistoryMiss":true,"attributesToSettle":["class","width","height"]}"#;
const BRAND: &str = "vandelay";
pub const LIVE: &str = "live";
const SSE: &str = "sse";

fn project_url(project: &str, rest: &str) -> String {
    let mut url = String::with_capacity(4 + project.len() + rest.len());
    url.push_str("/p/");
    url.push_str(project);
    url.push('/');
    url.push_str(rest);
    url
}

pub fn page(ctx: &Ctx<'_>, title: &str, main: Markup) -> Html<String> {
    let headers = ctx
        .csrf
        .map(|csrf| format!(r#"{{"X-Vandelay-Csrf":"{csrf}"}}"#));
    let events = ctx.live.map(|project| project_url(project, "events"));
    let prompts = ctx.live.map(|project| project_url(project, "prompts"));
    let markup = html! {
        (DOCTYPE)
        html lang="en" data-theme=[ctx.theme.name()] {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="htmx-config" content=(HTMX_CONFIG);
                title { (title) " - " (BRAND) }
                link rel="stylesheet" href=(ctx.assets.url(AssetId::Css));
                script defer src=(ctx.assets.url(AssetId::Htmx)) {}
                script defer src=(ctx.assets.url(AssetId::Sse)) {}
                script defer src=(ctx.assets.url(AssetId::App)) {}
            }
            body hx-headers=[headers] hx-ext=[ctx.live.map(|_| SSE)] sse-connect=[events.as_deref()] sse-close=[ctx.live.map(|_| END_EVENT)] {
                a class="skip-link" href="#main" { (ctx.text(Msg::UiSkipToContent)) }
                header class="app-header" {
                    a class="brand" href="/" { (LogoMark) span class="brand-name" { (BRAND) } }
                    (chrome(ctx))
                }
                div class="app-body" {
                    @if let Some(prompts) = &prompts {
                        div id=(PROMPTS) class="prompts" role="region" aria-live="polite" aria-label=(ctx.text(Msg::UiPrompts))
                            sse-swap=(PROMPT_EVENT) hx-swap="beforeend" {}
                        div hidden hx-get=(prompts) hx-trigger={ "sse:" (RESYNC_EVENT) }
                            hx-target={ "#" (PROMPTS) } hx-swap="innerHTML" {}
                    }
                    main id="main" tabindex="-1" { (main) }
                }
                div id=(LIVE) class="visually-hidden" role="status" aria-live="polite" aria-label=(ctx.text(Msg::UiLiveRegion))
                    sse-swap=[ctx.live.map(|_| LIVE_EVENT)] hx-swap=[ctx.live.map(|_| "innerHTML")] {}
                div id="alerts" role="alert" aria-label=(ctx.text(Msg::UiAlerts)) data-no-answer=(ctx.text(Msg::UiNoAnswer))
                    sse-swap=[ctx.live.map(|_| ALERT_EVENT)] hx-swap=[ctx.live.map(|_| "beforeend")] {}
            }
        }
    };
    Html(markup.into_string())
}

fn chrome(ctx: &Ctx<'_>) -> Markup {
    let other = match ctx.theme {
        Theme::Dark => Theme::Light,
        Theme::Light | Theme::System => Theme::Dark,
    };
    let theme = ctx.text(Msg::UiTheme);
    let sign_out = ctx.text(Msg::UiSignOut);
    html! {
        div class="header-actions" {
            form class="inline-form" method="post" action="/theme" {
                @if let Some(csrf) = ctx.csrf {
                    input type="hidden" name=(CSRF_FIELD) value=(csrf);
                }
                input type="hidden" name="back" value=(ctx.path);
                button class="pill ghost icon-only theme-toggle" type="submit" name="theme" value=[other.name()]
                    title=(theme) {
                    span class="when-light" {
                        (Icon::Moon)
                        span class="visually-hidden" { (ctx.text(Msg::UiThemeToDark)) }
                    }
                    span class="when-dark" {
                        (Icon::Sun)
                        span class="visually-hidden" { (ctx.text(Msg::UiThemeToLight)) }
                    }
                }
            }
            @if let Some(csrf) = ctx.csrf {
                form class="inline-form" method="post" action="/logout" {
                    input type="hidden" name=(CSRF_FIELD) value=(csrf);
                    button class="pill ghost icon-only" type="submit" aria-label=(sign_out) title=(sign_out) {
                        (Icon::LogOut)
                    }
                }
            }
        }
    }
}
