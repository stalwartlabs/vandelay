/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::mem;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vandelay_migrate::flow::fields::FieldId;
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::value::{ChoiceSpec, FieldEdit, Kind, Origin, Value};
use vandelay_migrate::flow::view::{Block, FieldView, Issue, Level, StepView};

use crate::keymap::Direction;
use crate::text::LOCALE;
use crate::widgets::input::Input;

pub const BOOL_ON: &str = "[x]";
pub const BOOL_OFF: &str = "[ ]";
const LIST_SEPARATOR: &str = " | ";

pub enum Editor {
    Text {
        input: Input,
        initial: Box<str>,
    },
    Secret {
        input: Input,
        set: bool,
    },
    Bool {
        value: bool,
        initial: bool,
    },
    Choice {
        choices: &'static [ChoiceSpec],
        at: Option<usize>,
        initial: Option<usize>,
    },
    Lines {
        items: Vec<Input>,
        at: usize,
        initial: Box<[Box<str>]>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Carry {
    Saved,
    Rejected,
    Refreshed,
}

pub struct Row {
    pub id: FieldId,
    pub section: Msg,
    pub advanced: bool,
    pub enabled: bool,
    pub origin: Origin,
    pub issue: Option<Issue>,
    pub editor: Editor,
    raised_for: Option<Value>,
}

#[derive(Default)]
pub struct Form {
    rows: Vec<Row>,
    focus: Option<usize>,
    advanced: bool,
    sent: Vec<FieldEdit>,
}

impl Editor {
    fn new(kind: Kind, value: &Value) -> Editor {
        match kind {
            Kind::Secret => Editor::Secret {
                input: Input::default(),
                set: matches!(value, Value::Secret(_)),
            },
            Kind::Bool => {
                let value = matches!(value, Value::Bool(true));
                Editor::Bool {
                    value,
                    initial: value,
                }
            }
            Kind::Choice(choices) => {
                let at = match value {
                    Value::Choice(name) | Value::Text(name) => {
                        choices.iter().position(|choice| choice.name == &**name)
                    }
                    _ => None,
                };
                Editor::Choice {
                    choices,
                    at,
                    initial: at,
                }
            }
            Kind::Regexes => {
                let initial: Box<[Box<str>]> = match value {
                    Value::List(items) => items.clone(),
                    _ => Box::default(),
                };
                let mut items: Vec<Input> = initial.iter().map(|item| Input::new(item)).collect();
                if items.is_empty() {
                    items.push(Input::default());
                }
                Editor::Lines {
                    at: items.len() - 1,
                    items,
                    initial,
                }
            }
            kind => {
                let mut text = String::new();
                let _ = value.write_cli(kind, &mut text);
                Editor::Text {
                    input: Input::new(&text),
                    initial: text.into_boxed_str(),
                }
            }
        }
    }

    pub fn is_dirty(&self) -> bool {
        match self {
            Editor::Text { input, initial } => input.value() != &**initial,
            Editor::Secret { input, .. } => !input.value().trim().is_empty(),
            Editor::Bool { value, initial } => value != initial,
            Editor::Choice { at, initial, .. } => at != initial,
            Editor::Lines { items, initial, .. } => {
                let mut typed = items
                    .iter()
                    .map(Input::value)
                    .filter(|item| !item.is_empty());
                let mut kept = initial.iter().map(AsRef::as_ref);
                loop {
                    match (typed.next(), kept.next()) {
                        (None, None) => return false,
                        (Some(a), Some(b)) if a == b => {}
                        _ => return true,
                    }
                }
            }
        }
    }

    fn value(&self) -> Value {
        match self {
            Editor::Text { input, .. } | Editor::Secret { input, .. } => {
                Value::Text(input.value().into())
            }
            Editor::Bool { value, .. } => Value::Bool(*value),
            Editor::Choice { choices, at, .. } => at
                .and_then(|at| choices.get(at))
                .map_or(Value::Absent, |choice| Value::Choice(choice.name.into())),
            Editor::Lines { items, .. } => Value::List(
                items
                    .iter()
                    .map(Input::value)
                    .filter(|item| !item.is_empty())
                    .map(Into::into)
                    .collect(),
            ),
        }
    }

    fn drop_literal_secret(&mut self) {
        if let Editor::Secret { input, .. } = self
            && Kind::Secret
                .accept(Value::Text(input.value().trim().into()))
                .is_err()
        {
            input.clear();
        }
    }

    fn keep(&mut self, old: &mut Editor) {
        match (self, old) {
            (Editor::Text { input, .. }, Editor::Text { input: typed, .. })
            | (Editor::Secret { input, .. }, Editor::Secret { input: typed, .. }) => {
                *input = mem::take(typed);
            }
            (Editor::Bool { value, .. }, Editor::Bool { value: typed, .. }) => *value = *typed,
            (Editor::Choice { at, .. }, Editor::Choice { at: typed, .. }) => *at = *typed,
            (
                Editor::Lines { items, at, .. },
                Editor::Lines {
                    items: typed,
                    at: typed_at,
                    ..
                },
            ) => {
                *items = mem::take(typed);
                *at = *typed_at;
            }
            _ => {}
        }
    }

    pub fn captures_text(&self) -> bool {
        matches!(
            self,
            Editor::Text { .. } | Editor::Secret { .. } | Editor::Lines { .. }
        )
    }

    pub fn write_shown(&self, out: &mut String) {
        match self {
            Editor::Text { input, .. } => out.push_str(input.value()),
            Editor::Secret { input, set } => {
                if input.is_empty() {
                    out.push_str(secret_label(*set).text(LOCALE));
                } else {
                    out.push_str(input.value());
                }
            }
            Editor::Bool { value, .. } => out.push_str(if *value { BOOL_ON } else { BOOL_OFF }),
            Editor::Choice { choices, at, .. } => {
                if let Some(choice) = at.and_then(|at| choices.get(at)) {
                    out.push_str(choice.label.text(LOCALE));
                }
            }
            Editor::Lines { items, .. } => {
                for (i, item) in items.iter().filter(|item| !item.is_empty()).enumerate() {
                    if i > 0 {
                        out.push_str(LIST_SEPARATOR);
                    }
                    out.push_str(item.value());
                }
            }
        }
    }

    fn handle(&mut self, key: KeyEvent) -> bool {
        match self {
            Editor::Text { input, .. } | Editor::Secret { input, .. } => input.handle(key),
            Editor::Bool { value, .. } => match key.code {
                KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right => {
                    *value = !*value;
                    true
                }
                _ => false,
            },
            Editor::Choice { choices, at, .. } => {
                let step = match key.code {
                    KeyCode::Backspace | KeyCode::Delete => {
                        *at = None;
                        return true;
                    }
                    KeyCode::Right | KeyCode::Char(' ') => 1,
                    KeyCode::Left => choices.len().saturating_sub(1),
                    KeyCode::Char(typed)
                        if typed.is_alphanumeric()
                            && !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        let start = at.map_or(0, |at| at + 1);
                        let starts = |choice: &ChoiceSpec| {
                            choice
                                .label
                                .text(LOCALE)
                                .chars()
                                .next()
                                .is_some_and(|first| first.eq_ignore_ascii_case(&typed))
                        };
                        let Some(found) = (start..choices.len())
                            .chain(0..start)
                            .find(|&index| choices.get(index).is_some_and(starts))
                        else {
                            return false;
                        };
                        *at = Some(found);
                        return true;
                    }
                    _ => return false,
                };
                if !choices.is_empty() {
                    *at = Some(at.map_or(0, |at| (at + step) % choices.len()));
                }
                true
            }
            Editor::Lines { items, at, .. } => match key.code {
                KeyCode::Enter => {
                    *at += 1;
                    items.insert(*at, Input::default());
                    true
                }
                KeyCode::Up if *at > 0 => {
                    *at -= 1;
                    true
                }
                KeyCode::Down if *at + 1 < items.len() => {
                    *at += 1;
                    true
                }
                KeyCode::Backspace
                    if items.len() > 1 && items.get(*at).is_some_and(Input::is_empty) =>
                {
                    items.remove(*at);
                    *at = at.saturating_sub(1);
                    true
                }
                _ => items.get_mut(*at).is_some_and(|item| item.handle(key)),
            },
        }
    }

    fn paste(&mut self, text: &str) {
        match self {
            Editor::Text { input, .. } | Editor::Secret { input, .. } => input.paste(text),
            Editor::Lines { items, at, .. } => {
                for (i, line) in text.lines().enumerate() {
                    if i > 0 {
                        *at += 1;
                        items.insert(*at, Input::default());
                    }
                    if let Some(item) = items.get_mut(*at) {
                        item.paste(line);
                    }
                }
            }
            Editor::Bool { .. } | Editor::Choice { .. } => {}
        }
    }
}

pub const fn secret_label(set: bool) -> Msg {
    if set {
        Msg::UiSecretSet
    } else {
        Msg::UiSecretNotSet
    }
}

impl Row {
    fn new(section: Msg, advanced: bool, field: &FieldView) -> Row {
        let editor = Editor::new(field.id.spec().kind, &field.value);
        Row {
            id: field.id,
            section,
            advanced,
            enabled: field.enabled,
            origin: field.origin,
            issue: field.issue.clone(),
            raised_for: field.issue.as_ref().map(|_| editor.value()),
            editor,
        }
    }

    pub fn shown_issue(&self) -> Option<&Issue> {
        self.issue.as_ref().filter(|_| {
            self.raised_for
                .as_ref()
                .is_some_and(|raised| *raised == self.editor.value())
        })
    }

    fn is_invalid(&self) -> bool {
        self.enabled
            && self
                .issue
                .as_ref()
                .is_some_and(|found| found.level == Level::Error)
    }
}

impl Form {
    pub fn new(view: &StepView) -> Form {
        let mut rows = Vec::new();
        for block in &view.blocks {
            if let Block::Fields {
                section,
                advanced,
                fields,
            } = block
            {
                rows.extend(
                    fields
                        .iter()
                        .map(|field| Row::new(*section, *advanced, field)),
                );
            }
        }
        let advanced = rows
            .iter()
            .find(|row| row.is_invalid())
            .is_some_and(|row| row.advanced);
        Form {
            rows,
            focus: None,
            advanced,
            sent: Vec::new(),
        }
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn focus(&self) -> Option<usize> {
        self.focus
    }

    pub fn row_mut(&mut self, at: usize) -> Option<&mut Row> {
        self.rows.get_mut(at)
    }

    pub fn focused(&self) -> Option<&Row> {
        self.focus.and_then(|at| self.rows.get(at))
    }

    pub fn shows_advanced(&self) -> bool {
        self.advanced
    }

    pub fn has_advanced(&self) -> bool {
        self.rows.iter().any(|row| row.advanced)
    }

    pub fn is_visible(&self, row: &Row) -> bool {
        self.advanced || !row.advanced
    }

    pub fn toggle_advanced(&mut self) {
        self.advanced = !self.advanced;
        if self.advanced {
            if let Some(at) = self.rows.iter().position(|row| row.advanced && row.enabled) {
                self.focus = Some(at);
            }
        } else if self.focused().is_some_and(|row| !self.is_visible(row)) {
            self.focus = None;
        }
    }

    pub fn show_advanced(&mut self) {
        self.advanced = true;
    }

    pub fn blur(&mut self) {
        self.focus = None;
    }

    pub fn focus_first_invalid(&mut self) -> bool {
        self.focus = self
            .rows
            .iter()
            .position(|row| row.is_invalid() && self.is_visible(row));
        self.focus.is_some()
    }

    pub fn move_focus(&mut self, by: Direction) -> bool {
        let editable = |at: &usize| {
            self.rows
                .get(*at)
                .is_some_and(|row| row.enabled && self.is_visible(row))
        };
        let n = self.rows.len();
        let next = match (self.focus, by) {
            (None, Direction::Forward) => (0..n).find(editable),
            (None, Direction::Back) => (0..n).rev().find(editable),
            (Some(at), Direction::Forward) => (at + 1..n).chain(0..=at).find(editable),
            (Some(at), Direction::Back) => (0..at).rev().chain((at..n).rev()).find(editable),
        };
        if next.is_some() {
            self.focus = next;
        }
        next.is_some()
    }

    pub fn captures_text(&self) -> bool {
        self.focused().is_some_and(|row| row.editor.captures_text())
    }

    pub fn handle(&mut self, key: KeyEvent) -> bool {
        self.focus
            .and_then(|at| self.rows.get_mut(at))
            .is_some_and(|row| row.editor.handle(key))
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(row) = self.focus.and_then(|at| self.rows.get_mut(at)) {
            row.editor.paste(text);
        }
    }

    pub fn keep_focus(&mut self, old: &Form) {
        if let Some(kept) = old.focused() {
            self.focus = self
                .rows
                .iter()
                .position(|row| row.id == kept.id && row.enabled);
        }
    }

    pub fn keep_typed(&mut self, old: &mut Form, carry: Carry) {
        for row in &mut self.rows {
            let Some(kept) = old
                .rows
                .iter_mut()
                .find(|kept| kept.id == row.id && kept.editor.is_dirty())
            else {
                continue;
            };
            match carry {
                Carry::Saved => {
                    let typed = kept.editor.value();
                    if !old
                        .sent
                        .iter()
                        .any(|sent| sent.field == row.id && sent.value == typed)
                    {
                        row.editor.keep(&mut kept.editor);
                    }
                }
                Carry::Refreshed | Carry::Rejected => {
                    mem::swap(&mut row.editor, &mut kept.editor);
                    if carry == Carry::Rejected {
                        row.editor.drop_literal_secret();
                        row.raised_for = row.issue.as_ref().map(|_| row.editor.value());
                    } else if row.issue == kept.issue {
                        row.raised_for = kept.raised_for.take();
                    }
                }
            }
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.rows.iter().any(|row| row.editor.is_dirty())
    }

    pub fn refused_only_hidden(&self, issues: &[Issue], next: &Form) -> bool {
        issues
            .iter()
            .filter(|issue| issue.level == Level::Error)
            .all(|issue| {
                issue.msg == Msg::IssueNotVisible
                    && issue.field.is_some_and(|field| {
                        self.sent.iter().any(|sent| sent.field == field)
                            && next.rows.iter().all(|row| row.id != field)
                    })
            })
    }

    pub fn edits(&mut self) -> Vec<FieldEdit> {
        self.sent.clear();
        self.sent.extend(
            self.rows
                .iter()
                .filter(|row| row.enabled && row.editor.is_dirty())
                .map(|row| FieldEdit {
                    field: row.id,
                    value: row.editor.value(),
                }),
        );
        self.sent.clone()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/tui/src/form/tests.rs"]
mod tests;
