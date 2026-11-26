/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use maud::{Markup, html};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::OverrideView;
use vandelay_migrate::jobs::AccountId;

use crate::render::RenderCtx;
use crate::render::icon::Icon;

use super::control::{self, Input};
use super::fields::RowIds;
use super::{STEP_TARGET, csrf};

pub const WAS_PREFIX: &str = "was.";

pub fn render(rc: &RenderCtx<'_>, account: AccountId, rows: &[OverrideView]) -> Markup {
    let action = rc.url(format_args!("accounts/{account}/override"));
    html! {
        form class="overrides" method="post" action=(action) novalidate
            hx-post=(action) hx-target=(STEP_TARGET) hx-swap="outerHTML" {
            (csrf(rc))
            fieldset class="field-grid" {
                legend { (Icon::Settings) (rc.text(Msg::UiOverrides)) }
                @for view in rows {
                    (row(rc, view))
                }
            }
            div class="form-actions" {
                button class="pill primary" type="submit" { (rc.text(Msg::UiSave)) }
            }
        }
    }
}

fn row(rc: &RenderCtx<'_>, view: &OverrideView) -> Markup {
    let name = view.key.name();
    let ids = RowIds::new("o", name, view.reason.is_some());
    let input = Input {
        kind: view.key.kind(),
        name,
        id: &ids.control,
        value: &view.value,
        enabled: view.enabled,
        required: false,
        invalid: false,
        described: view.reason.map(|_| &*ids.issue),
        form: None,
        focus: false,
    };
    let state = if view.overridden {
        Msg::UiOverridden
    } else {
        Msg::UiInherited
    };
    let label = html! {
        label for=(ids.control) { (rc.text(view.key.label())) }
        " "
        span class={ "badge" @if view.overridden { " ok" } } { (rc.text(state)) }
    };
    html! {
        div class={ "field-row" @if input.labels_after() { " check" } } data-override=(name) {
            @if view.enabled {
                input type="hidden" name={ (WAS_PREFIX) (name) } value=(input.text());
            }
            @if input.labels_after() {
                div class="check-line" { (control::render(rc, &input)) (label) }
            } @else {
                div class="label-line" { (label) }
                (control::render(rc, &input))
            }
            @if let Some(reason) = view.reason {
                p class="help" id=(ids.issue) { (rc.text(reason)) }
            }
        }
    }
}
