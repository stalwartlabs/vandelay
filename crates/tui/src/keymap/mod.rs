/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod global;

use std::iter;

use crate::screens::{dialog, ops, project, start, step};
use crate::widgets::table;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub use global::GlobalAction;

pub type Key = (KeyCode, KeyModifiers);

pub const NONE: KeyModifiers = KeyModifiers::NONE;
pub const CTRL: KeyModifiers = KeyModifiers::CONTROL;
pub const SHIFT: KeyModifiers = KeyModifiers::SHIFT;

pub const fn key(c: char) -> Key {
    (KeyCode::Char(c), NONE)
}

pub const fn upper(c: char) -> Key {
    (KeyCode::Char(c), SHIFT)
}

pub const fn ctrl(c: char) -> Key {
    (KeyCode::Char(c), CTRL)
}

pub const fn code(code: KeyCode) -> Key {
    (code, NONE)
}

pub const fn shifted(code: KeyCode) -> Key {
    (code, SHIFT)
}

pub struct Binding<A> {
    pub keys: &'static [Key],
    pub action: A,
}

impl<A> Binding<A> {
    pub fn takes(&self, key: Key) -> bool {
        self.keys.iter().any(|&own| same_key(own, key))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hint {
    pub label: &'static str,
    pub desc: &'static str,
    pub footer: Option<&'static str>,
}

macro_rules! footer {
    (-) => {
        None
    };
    ($short:literal) => {
        Some($short)
    };
}

pub(crate) use footer;

macro_rules! keys {
    ($vis:vis $keys:ident, $hvis:vis $hints:ident: $action:ident;
     $($label:literal $act:ident $desc:tt $footer:tt [$($key:expr),* $(,)?]),* $(,)?) => {
        $vis const $keys: &[$crate::keymap::Binding<$action>] = &[$(
            $crate::keymap::Binding {
                keys: &[$($key),*],
                action: $action::$act,
            }
        ),*];
        $hvis const $hints: &[$crate::keymap::Hint] = &[$(
            $crate::keymap::Hint {
                label: $label,
                desc: $desc,
                footer: $crate::keymap::footer!($footer),
            }
        ),*];
    };
}

pub(crate) use keys;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Idle(u64);

impl Idle {
    pub fn of<A>(bindings: &[Binding<A>], idle: impl Fn(&Binding<A>) -> bool) -> Idle {
        Idle(
            bindings
                .iter()
                .zip(0..u64::BITS)
                .filter(|(binding, _)| idle(binding))
                .fold(0, |mask, (_, bit)| mask | 1 << bit),
        )
    }

    pub fn hides(self, at: usize) -> bool {
        u32::try_from(at)
            .ok()
            .and_then(|bit| self.0.checked_shr(bit))
            .is_some_and(|mask| mask & 1 == 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Under {
    pub context: Context,
    shadowed: u64,
}

impl Under {
    pub fn new<A>(context: Context, bindings: &[Binding<A>], taken: impl Fn(Key) -> bool) -> Under {
        let shadowed = bindings
            .iter()
            .zip(0..u64::BITS)
            .filter(|(binding, _)| {
                !binding.keys.is_empty() && binding.keys.iter().all(|&key| taken(key))
            })
            .fold(0, |mask, (_, bit)| mask | 1 << bit);
        Under { context, shadowed }
    }

    pub fn without(self, idle: Idle) -> Under {
        Under {
            shadowed: self.shadowed | idle.0,
            ..self
        }
    }

    pub fn hints(self) -> impl Iterator<Item = &'static Hint> {
        self.context
            .hints()
            .iter()
            .zip((0..u64::BITS).map(Some).chain(iter::repeat(None)))
            .filter(move |(_, bit)| bit.is_none_or(|bit| self.shadowed >> bit & 1 == 0))
            .map(|(hint, _)| hint)
    }
}

fn same_key((code, mods): Key, (other, other_mods): Key) -> bool {
    code == other && mods.difference(SHIFT) == other_mods.difference(SHIFT)
}

pub fn matches(keys: &[Key], event: KeyEvent) -> bool {
    let mods = event.modifiers.difference(SHIFT);
    keys.iter()
        .any(|&(code, m)| code == event.code && m.difference(SHIFT) == mods)
}

pub fn resolve<A: Copy>(table: &[Binding<A>], event: KeyEvent) -> Option<A> {
    table
        .iter()
        .find(|binding| matches(binding.keys, event))
        .map(|binding| binding.action)
}

pub fn is_text(event: KeyEvent) -> bool {
    if event.modifiers.contains(CTRL) && !event.modifiers.contains(KeyModifiers::ALT) {
        return matches!(event.code, KeyCode::Char('a' | 'e' | 'u' | 'k' | 'w'));
    }
    !event.modifiers.intersects(CTRL | KeyModifiers::ALT)
        && matches!(
            event.code,
            KeyCode::Char(_)
                | KeyCode::Backspace
                | KeyCode::Delete
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Home
                | KeyCode::End
        )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Context {
    Start,
    NewProject,
    Project,
    Step,
    StepField,
    StepText,
    StepDetect,
    DetectHeld,
    StepCli,
    StepGuide,
    StepRow,
    Unlock,
    Quit,
    Confirm,
    ConfirmTyped,
    Bulk,
    Choice,
    Prompt,
    Downloads,
    DownloadField,
    Downloaded,
    Dashboard,
    Account,
    Preflight,
    OpsGoto,
    OpsDomain,
    CutoverProxy,
    CutoverDomain,
    Verify,
    StepTable,
    StepFilter,
}

impl Context {
    pub fn name(self) -> &'static str {
        match self {
            Context::Start => "Projects",
            Context::NewProject => "New project",
            Context::Project => "Project",
            Context::Step => "Step",
            Context::StepField | Context::StepText => "Edit",
            Context::StepDetect | Context::DetectHeld => "Detect",
            Context::StepCli => "Command",
            Context::StepGuide => "Guide",
            Context::StepRow => "Row",
            Context::Unlock => "Unlock",
            Context::Quit => "Quit",
            Context::Confirm | Context::ConfirmTyped | Context::Bulk => "Confirm",
            Context::Choice => "Choose",
            Context::Prompt => "Runner request",
            Context::Downloads | Context::DownloadField | Context::Downloaded => "Downloads",
            Context::Dashboard => "Dashboard",
            Context::Account => "Account",
            Context::Preflight => "Pre-flight",
            Context::OpsGoto => "Open account",
            Context::OpsDomain => "Domain",
            Context::CutoverProxy => "Cutover by proxy",
            Context::CutoverDomain => "Cutover by domain",
            Context::Verify => "Verify and finish",
            Context::StepTable => "Table",
            Context::StepFilter => "Filter",
        }
    }

    pub fn captures_text(self) -> bool {
        matches!(
            self,
            Context::NewProject
                | Context::StepText
                | Context::StepDetect
                | Context::OpsGoto
                | Context::OpsDomain
                | Context::Unlock
                | Context::Prompt
                | Context::DownloadField
                | Context::StepFilter
        )
    }

    pub fn types_question_mark(self) -> bool {
        self.captures_text()
    }

    pub fn hints(self) -> &'static [Hint] {
        match self {
            Context::Start => start::HINTS,
            Context::NewProject => start::NEW_HINTS,
            Context::Project => project::HINTS,
            Context::Step => step::HINTS,
            Context::StepField | Context::StepText => step::EDIT_HINTS,
            Context::StepDetect => step::DETECT_HINTS,
            Context::StepCli | Context::DetectHeld => step::CLI_HINTS,
            Context::StepGuide | Context::StepRow => step::GUIDE_HINTS,
            Context::Unlock => dialog::UNLOCK_HINTS,
            Context::Quit => dialog::QUIT_HINTS,
            Context::Confirm => dialog::confirm::CONFIRM_HINTS,
            Context::ConfirmTyped => dialog::confirm::TYPED_HINTS,
            Context::Bulk => dialog::bulk::BULK_HINTS,
            Context::Choice => dialog::choice::CHOICE_HINTS,
            Context::Prompt => dialog::prompt::PROMPT_HINTS,
            Context::Downloads => dialog::downloads::DOWNLOAD_HINTS,
            Context::DownloadField => dialog::downloads::FIELD_HINTS,
            Context::Downloaded => dialog::downloads::WRITTEN_HINTS,
            Context::Dashboard => ops::DASHBOARD_HINTS,
            Context::Account => ops::ACCOUNT_HINTS,
            Context::Preflight => ops::PREFLIGHT_HINTS,
            Context::OpsGoto => ops::GOTO_HINTS,
            Context::OpsDomain => ops::DOMAIN_HINTS,
            Context::CutoverProxy => ops::PROXY_HINTS,
            Context::CutoverDomain => ops::CHECKLIST_HINTS,
            Context::Verify => ops::VERIFY_HINTS,
            Context::StepTable => table::HINTS,
            Context::StepFilter => table::FILTER_HINTS,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/keymap/tests.rs"]
mod tests;
