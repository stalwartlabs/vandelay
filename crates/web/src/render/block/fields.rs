/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use maud::{Markup, html};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::value::{Kind, Origin};
use vandelay_migrate::flow::view::{FieldView, Issue, Level};

use crate::render::RenderCtx;
use crate::render::icon::Icon;

use super::control::{self, Input};
use super::{STEP_FORM, notice};

pub fn render(rc: &RenderCtx<'_>, section: Msg, advanced: bool, fields: &[FieldView]) -> Markup {
    let body = html! {
        fieldset class="field-grid" {
            @if !advanced {
                legend { (Icon::Settings) (rc.text(section)) }
            }
            @for field in fields {
                (row(rc, field))
            }
        }
    };
    if advanced {
        let open = fields.iter().any(|field| field.issue.is_some());
        html! {
            details class="advanced" open[open] {
                summary { (rc.text(Msg::SectionAdvanced)) }
                (body)
            }
        }
    } else {
        body
    }
}

pub struct RowIds {
    pub control: String,
    pub help: String,
    pub issue: String,
    pub described: String,
}

impl RowIds {
    pub fn new(prefix: &str, name: &str, with_issue: bool) -> RowIds {
        let mut control = String::with_capacity(prefix.len() + name.len() + 1);
        let _ = write!(control, "{prefix}-{name}");
        let mut help = String::with_capacity(control.len() + 5);
        let _ = write!(help, "{control}-help");
        let mut issue = String::with_capacity(control.len() + 6);
        let _ = write!(issue, "{control}-issue");
        let mut described = String::with_capacity(help.len() + 1 + issue.len());
        described.push_str(&help);
        if with_issue {
            described.push(' ');
            described.push_str(&issue);
        }
        RowIds {
            control,
            help,
            issue,
            described,
        }
    }
}

fn row(rc: &RenderCtx<'_>, field: &FieldView) -> Markup {
    let spec = field.id.spec();
    let ids = RowIds::new("f", spec.key, field.issue.is_some());
    let input = Input {
        kind: spec.kind,
        name: spec.key,
        id: &ids.control,
        value: &field.value,
        enabled: field.enabled,
        required: spec.required,
        invalid: field
            .issue
            .as_ref()
            .is_some_and(|found| found.level == Level::Error),
        described: Some(&ids.described),
        form: Some(STEP_FORM),
        focus: field.issue.is_some() && rc.focus == Some(field.id),
    };
    let label = html! {
        label for=(ids.control) { (rc.text(spec.label)) }
        @if matches!(spec.kind, Kind::Secret) {
            " " (control::secret_status(rc, &field.value))
        }
        @if let Origin::Detected { confidence, .. } = field.origin {
            " " span class="badge" {
                (rc.msg(Msg::OriginDetected, &[Arg::Msg(confidence.into())]))
            }
        }
    };
    html! {
        div class={ "field-row" @if input.labels_after() { " check" } } data-field=(spec.key) {
            @if input.labels_after() {
                div class="check-line" { (control::render(rc, &input)) (label) }
            } @else {
                div class="label-line" { (label) }
                (control::render(rc, &input))
            }
            p class="help" id=(ids.help) { (rc.text(spec.help)) }
            @if let Some(found) = &field.issue {
                (issue(rc, found, &ids.issue))
            }
        }
    }
}

pub fn issue(rc: &RenderCtx<'_>, found: &Issue, id: &str) -> Markup {
    html! {
        p class={ "issue " (notice::class(found.level)) } id=(id) {
            (notice::icon(found.level))
            span class="visually-hidden" { (rc.text(found.level.label())) ": " }
            (rc.msg(found.msg, &found.args))
        }
    }
}
