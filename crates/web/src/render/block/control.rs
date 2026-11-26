/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use maud::{Markup, html};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::value::{Kind, Value};

use crate::render::RenderCtx;

const TEXTAREA_ROWS: u8 = 4;
const BOOL_FALSE: &str = "false";
const BOOL_TRUE: &str = "true";
const SECRET_PLACEHOLDER: &str = "env:NAME | file:PATH | ask";

#[derive(Debug, Clone, Copy)]
pub struct Input<'a> {
    pub kind: Kind,
    pub name: &'a str,
    pub id: &'a str,
    pub value: &'a Value,
    pub enabled: bool,
    pub required: bool,
    pub invalid: bool,
    pub described: Option<&'a str>,
    pub form: Option<&'a str>,
    pub focus: bool,
}

impl Input<'_> {
    pub const fn labels_after(&self) -> bool {
        matches!(self.kind, Kind::Bool)
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        let _ = self.value.write_cli(self.kind, &mut out);
        out
    }
}

pub fn secret_status(rc: &RenderCtx<'_>, value: &Value) -> Markup {
    let set = matches!(value, Value::Secret(_));
    html! {
        span class={ "badge" @if set { " ok" } } {
            (rc.text(if set { Msg::UiSecretSet } else { Msg::UiSecretNotSet }))
        }
    }
}

pub fn render(rc: &RenderCtx<'_>, input: &Input<'_>) -> Markup {
    let disabled = !input.enabled;
    let invalid = input.invalid.then_some("true");
    let required = input.required.then_some("true");
    match input.kind {
        Kind::Secret => html! {
            input type="text" name=(input.name) id=(input.id) form=[input.form] class="mono"
                autocomplete="off" spellcheck="false" placeholder=(SECRET_PLACEHOLDER)
                disabled[disabled] autofocus[input.focus]
                aria-describedby=[input.described] aria-invalid=[invalid] aria-required=[required];
        },
        Kind::Bool => {
            let checked = matches!(input.value, Value::Bool(true));
            html! {
                input type="hidden" name=(input.name) value=(BOOL_FALSE) form=[input.form] disabled[disabled];
                input type="checkbox" name=(input.name) id=(input.id) value=(BOOL_TRUE) form=[input.form]
                    checked[checked] disabled[disabled] autofocus[input.focus]
                    aria-describedby=[input.described] aria-invalid=[invalid];
            }
        }
        Kind::Choice(choices) => {
            let current = match input.value {
                Value::Choice(name) | Value::Text(name) => Some(&**name),
                _ => None,
            };
            let known = current.filter(|name| choices.iter().any(|choice| choice.name == *name));
            html! {
                select name=(input.name) id=(input.id) form=[input.form] disabled[disabled]
                    autofocus[input.focus] aria-describedby=[input.described] aria-invalid=[invalid] aria-required=[required] {
                    @if known.is_none() || !input.required {
                        option value="" selected[known.is_none()] { (rc.text(Msg::UiChoiceNotSet)) }
                    }
                    @for choice in choices {
                        option value=(choice.name) selected[known == Some(choice.name)] {
                            (rc.text(choice.label))
                        }
                    }
                }
            }
        }
        Kind::Regexes => html! {
            textarea name=(input.name) id=(input.id) form=[input.form] rows=(TEXTAREA_ROWS)
                class="mono" spellcheck="false" disabled[disabled] autofocus[input.focus]
                aria-describedby=[input.described] aria-invalid=[invalid] aria-required=[required] {
                (input.text())
            }
        },
        Kind::Number { min, max } => html! {
            input type="number" name=(input.name) id=(input.id) form=[input.form]
                min=(min) max=(max) value=(input.text()) disabled[disabled] autofocus[input.focus]
                aria-describedby=[input.described] aria-invalid=[invalid] aria-required=[required];
        },
        kind => {
            let (ty, class) = match kind {
                Kind::Url(_) => ("url", None),
                Kind::Email => ("email", None),
                Kind::Sha256 | Kind::Path | Kind::Csv(_) => ("text", Some("mono")),
                _ => ("text", None),
            };
            let maxlength = match kind {
                Kind::Text { max } => Some(max),
                _ => None,
            };
            html! {
                input type=(ty) name=(input.name) id=(input.id) form=[input.form] class=[class]
                    maxlength=[maxlength] value=(input.text()) spellcheck="false" disabled[disabled]
                    autofocus[input.focus] aria-describedby=[input.described] aria-invalid=[invalid] aria-required=[required];
            }
        }
    }
}
