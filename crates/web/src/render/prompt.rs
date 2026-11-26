/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use maud::{Markup, html};
use vandelay_migrate::flow::event::{AlertKind, ProgressView, PromptKind, PromptView};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::pending::Totals;
use vandelay_migrate::flow::view::{Datum, Level};
use vandelay_migrate::jobs::AccountId;
use vandelay_migrate::plan::Plan;

use axum::response::Html;

use crate::destination::Destination;
use crate::render::block::summary::datum;
use crate::render::block::{csrf, notice};
use crate::render::{Ctx, RenderCtx, layout};

const HOST_SEPARATOR: &str = ", ";
const HTTPS: &str = "https://";
pub const PROMPTS: &str = "prompts";
pub const PROMPT_EVENT: &str = "prompt";
pub const ALERT_EVENT: &str = "alert";
pub const LIVE_EVENT: &str = "live";
pub const RESYNC_EVENT: &str = "resync";
pub const JOB_EVENT: &str = "job";
pub const CHANGED_EVENT: &str = "changed";
pub const END_EVENT: &str = "end";
pub const STOPPED_EVENT: &str = "stopped";
pub const PROMPT_FIELD: &str = "prompt";
pub const KEY_FIELD: &str = "key";
pub const SHOWN_FIELD: &str = "to";
pub const VALUE_FIELD: &str = "value";

#[derive(Debug, Clone, Copy)]
pub enum DomId {
    Prompt(u64),
    Closed(u64),
    Progress(AccountId),
}

impl fmt::Display for DomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DomId::Prompt(id) => write!(f, "prompt-{id}"),
            DomId::Closed(id) => write!(f, "closed-{id}"),
            DomId::Progress(account) => write!(f, "progress-{account}"),
        }
    }
}

pub fn sections(rc: &RenderCtx<'_>, prompts: &[PromptView], plan: Option<&Plan>) -> Markup {
    html! {
        @for shown in prompts {
            (prompt(rc, shown, plan))
        }
    }
}

pub fn page(
    ctx: &Ctx<'_>,
    project: &str,
    prompts: &[PromptView],
    plan: Option<&Plan>,
    note: Option<Markup>,
) -> Html<String> {
    let rc = RenderCtx::of_ctx(ctx, project);
    let title = ctx.text(Msg::UiPrompts);
    let main = html! {
        h1 { (title) }
        div id=(PROMPTS) class="prompts" role="region" aria-live="polite" aria-label=(title) {
            @if let Some(note) = note {
                (note)
            }
            @if prompts.is_empty() {
                p { (rc.text(Msg::UiPromptsNone)) }
            }
            (sections(&rc, prompts, plan))
        }
    };
    layout::page(ctx, title, main)
}

pub fn prompt(rc: &RenderCtx<'_>, prompt: &PromptView, plan: Option<&Plan>) -> Markup {
    let base = DomId::Prompt(prompt.id).to_string();
    let title = format!("{base}-title");
    html! {
        section id=(base) class="tile prompt" aria-labelledby=(title)
            sse-swap=(DomId::Closed(prompt.id)) hx-swap="delete" {
            @match &prompt.kind {
                PromptKind::Secret { key, label } => {
                    h2 id=(title) { (rc.text(Msg::UiPrompts)) }
                    (secret(rc, prompt.id, key, *label, &base, Destination::of(plan, key)))
                }
                PromptKind::DeviceCode { url, code, message, .. } => {
                    h2 id=(title) { (rc.text(Msg::UiPrompts)) }
                    p {
                        @match message {
                            Some(message) => (message),
                            None => (rc.msg(Msg::UiPromptDeviceCode, &[Arg::Text(url.clone()), Arg::Text(code.clone())])),
                        }
                    }
                    @if url.starts_with(HTTPS) {
                        p { a href=(url) rel="noreferrer noopener" target="_blank" { (url) } }
                    }
                }
                PromptKind::Unlock => {
                    h2 id=(title) { (rc.text(Msg::UiPrompts)) }
                    p { (rc.text(Msg::UiPromptUnlock)) }
                }
            }
        }
    }
}

fn secret(
    rc: &RenderCtx<'_>,
    id: u64,
    key: &str,
    label: Msg,
    base: &str,
    to: Destination<'_>,
) -> Markup {
    let action = rc.url(format_args!("secrets"));
    let described = format!("{base}-destination");
    let value = format!("{base}-value");
    html! {
        div id=(described) { (destination(rc, label, to)) }
        form class="stack-form" method="post" action=(action)
            hx-post=(action) hx-target={ "#" (base) } hx-swap="outerHTML" {
            (csrf(rc))
            input type="hidden" name=(PROMPT_FIELD) value=(id);
            input type="hidden" name=(KEY_FIELD) value=(key);
            input type="hidden" name=(SHOWN_FIELD) value=(to.token());
            div class="field-row" {
                label for=(value) { (rc.text(label)) }
                input type="password" id=(value) name=(VALUE_FIELD) autocomplete="off" required aria-describedby=(described);
            }
            button class="pill primary" type="submit" { (rc.text(Msg::UiPromptSend)) }
        }
    }
}

pub fn alert(rc: &RenderCtx<'_>, account: AccountId, alert: &AlertKind) -> Markup {
    let account = Arg::display(&account);
    match alert {
        AlertKind::Throttled { host, wait } => notice::render(
            rc,
            Level::Warn,
            Msg::UiAlertThrottled,
            &[Arg::Text(host.clone()), account, Arg::Seconds(*wait)],
        ),
    }
}

pub fn live(rc: &RenderCtx<'_>, totals: &Totals) -> Markup {
    html! {
        p {
            (rc.msg(Msg::UiLiveSummary, &[
                Arg::Count(totals.running),
                Arg::Count(totals.throttled),
                Arg::Count(totals.failed),
            ]))
        }
    }
}

pub fn progress(rc: &RenderCtx<'_>, progress: &ProgressView) -> Markup {
    let counts = match progress.total {
        Some(total) => Datum::Msg {
            msg: Msg::SummaryCopiedOf,
            args: Box::new([Arg::Count(progress.done), Arg::Count(total)]),
        },
        None => Datum::Count(progress.done),
    };
    html! {
        span class="progress-cell" {
            span class="counts" { (datum(rc, &counts)) }
            @if let Some(total) = progress.total.filter(|total| *total > 0) {
                progress value=(progress.done.min(total)) max=(total) aria-hidden="true" {}
            }
        }
    }
}

pub fn destination(rc: &RenderCtx<'_>, label: Msg, destination: Destination<'_>) -> Markup {
    let text = match destination {
        Destination::Hosts { section, hosts } => {
            let mut list = String::with_capacity(
                hosts
                    .iter()
                    .map(|host| host.len() + HOST_SEPARATOR.len())
                    .sum::<usize>()
                    .saturating_sub(HOST_SEPARATOR.len()),
            );
            for host in hosts.iter() {
                if !list.is_empty() {
                    list.push_str(HOST_SEPARATOR);
                }
                list.push_str(host);
            }
            rc.msg(
                Msg::UiPromptDestination,
                &[
                    Arg::Msg(label),
                    Arg::Text(list.into_boxed_str()),
                    Arg::Text(section.into()),
                ],
            )
        }
        Destination::Unset { section } => rc.msg(
            Msg::UiPromptDestinationUnset,
            &[Arg::Msg(label), Arg::Text(section.into())],
        ),
    };
    html! {
        p class="prompt-destination" { (text) }
    }
}
