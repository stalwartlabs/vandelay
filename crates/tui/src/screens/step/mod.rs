/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod render;

pub(crate) use render::{LabelColumn, Lines, NO_MARKER};

use std::mem;

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use vandelay_migrate::flow::api::{AccountRef, ActionOn, Side};
use vandelay_migrate::flow::id::{ActionId, StepId, TableId, TestId};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::table::Row;
use vandelay_migrate::flow::value::FieldEdit;
use vandelay_migrate::flow::view::{ActionView, Block, Level, StepView};
use vandelay_migrate::jobs::AccountId;

use crate::form::{Carry, Editor, Form};
use crate::keymap::{
    Context, Direction, Hint, Idle, Key, Under, code, ctrl, key, keys, matches, resolve, shifted,
};
use crate::screens::ops::{Ops, OpsAction, find};
use crate::widgets::input::Input;
use crate::widgets::table::{self, TableAction, TableView};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepAction {
    Next,
    Back,
    Save,
    Fields,
    FieldsBack,
    Advanced,
    Guide,
    Cli,
    Detect,
    Test,
    Discover,
    Up,
    Down,
    PageUp,
    PageDown,
}

impl StepAction {
    const fn sends(self) -> Option<ActionId> {
        match self {
            StepAction::Discover => Some(ActionId::Discover),
            _ => None,
        }
    }
}

keys! { pub KEYS, pub HINTS: StepAction;
    "enter" Next "save and go to the next step" "next" [code(KeyCode::Enter)],
    "esc" Back "save and go back" "back" [code(KeyCode::Esc)],
    "^s" Save "save this step" "save" [ctrl('s')],
    "tab" Fields "edit the fields" "edit" [code(KeyCode::Tab)],
    "S-tab" FieldsBack "edit the last field" - [shifted(KeyCode::BackTab), code(KeyCode::BackTab)],
    "a" Advanced "show or hide the advanced fields" - [key('a')],
    "g" Guide "show the step's guide" "guide" [key('g')],
    "c" Cli "show the CLI command" "command" [key('c')],
    "d" Detect "find the server from an address (optional)" "detect" [key('d')],
    "t" Test "test the connection (saves the step first)" "test" [key('t')],
    "^d" Discover "discover the accounts on the source (saves the step first)" - [ctrl('d')],
    "↑ k" Up "scroll up" - [code(KeyCode::Up), key('k')],
    "↓ j" Down "scroll down" - [code(KeyCode::Down), key('j')],
    "pgup" PageUp "page up" - [code(KeyCode::PageUp)],
    "pgdn" PageDown "page down" - [code(KeyCode::PageDown)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditAction {
    Next,
    Leave,
    Save,
    Field,
    FieldBack,
}

keys! { pub EDIT_KEYS, pub EDIT_HINTS: EditAction;
    "enter" Next "save and go to the next step (a new line in a list)" "next step" [code(KeyCode::Enter)],
    "esc" Leave "stop editing" "done" [code(KeyCode::Esc)],
    "^s" Save "save this step" "save" [ctrl('s')],
    "tab ↓" Field "next field" "next field" [code(KeyCode::Tab), code(KeyCode::Down)],
    "S-tab ↑" FieldBack "previous field" "previous" [shifted(KeyCode::BackTab), code(KeyCode::BackTab), code(KeyCode::Up)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAction {
    Run,
    Close,
}

keys! { pub DETECT_KEYS, pub DETECT_HINTS: OverlayAction;
    "enter" Run "detect" "detect" [code(KeyCode::Enter)],
    "esc" Close "cancel" "cancel" [code(KeyCode::Esc)],
}

pub const CLI_HINTS: &[Hint] = &[Hint {
    label: "any key",
    desc: "close",
    footer: Some("close"),
}];

pub const GUIDE_HINTS: &[Hint] = &[
    Hint {
        label: "↑↓ pgup pgdn",
        desc: "scroll",
        footer: Some("scroll"),
    },
    Hint {
        label: "any other key",
        desc: "close",
        footer: Some("close"),
    },
];

const QUIT: &[Key] = &[ctrl('c')];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Stay,
    Next,
    Back,
    Discover,
    Test,
}

pub enum Command {
    Go(StepId),
    Leave,
    Save { edits: Vec<FieldEdit>, then: Then },
    Detect { input: Box<str>, side: Side },
    Test(TestId),
    Action { action: ActionId, on: ActionOn },
    OpenAccount(AccountRef),
    Downloads,
    Unavailable(ActionView),
}

pub enum Handled {
    Command(Command),
    Consumed,
    Ignored,
}

enum Overlay {
    None,
    Cli,
    Guide(Scroll),
    Detect(Input),
    Row(Box<(TableId, Row)>, Scroll),
    DetectHeld,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Detection {
    #[default]
    Open,
    Held,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Scroll {
    top: u16,
    page: u16,
    max: u16,
}

impl Scroll {
    fn by(&mut self, delta: i32) {
        let next = (i32::from(self.top) + delta).clamp(0, i32::from(self.max));
        self.top = u16::try_from(next).unwrap_or(self.top);
    }
}

pub struct Step {
    view: Box<StepView>,
    form: Form,
    tables: Vec<TableView>,
    table: Option<usize>,
    overlay: Overlay,
    scroll: u16,
    height: u16,
    lines: usize,
    ops: Option<Ops>,
    detection: Detection,
}

fn lists_discovered(view: &StepView) -> bool {
    view.step == StepId::Accounts
        && view.blocks.iter().any(|block| {
            matches!(
                block,
                Block::Notice {
                    msg: Msg::DiscoveryDone,
                    ..
                }
            )
        })
        && !view.blocks.iter().any(|block| {
            matches!(
                block,
                Block::Table {
                    table: TableId::Accounts,
                    ..
                }
            )
        })
}

pub fn key_label(action: ActionId) -> Option<&'static str> {
    KEYS.iter()
        .zip(HINTS)
        .find(|(binding, _)| binding.action.sends() == Some(action))
        .map(|(_, hint)| hint.label)
}

impl Step {
    pub fn new(view: Box<StepView>) -> Step {
        let mut form = Form::new(&view);
        form.focus_first_invalid();
        let mut tables: Vec<TableView> = view
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Table { table, .. } => Some(TableView::new(*table)),
                _ => None,
            })
            .collect();
        if lists_discovered(&view) {
            tables.push(TableView::counting_selection(TableId::Accounts));
        }
        let ops = Ops::new(&view);
        let mut step = Step {
            view,
            form,
            tables,
            table: None,
            overlay: Overlay::None,
            scroll: 0,
            height: 0,
            lines: 0,
            ops,
            detection: Detection::Open,
        };
        let editable = step
            .form
            .rows()
            .iter()
            .any(|row| row.enabled && step.form.is_visible(row));
        if !editable && step.ops.is_none() {
            step.focus_table(Some(0));
        }
        step
    }

    pub fn inherit(&mut self, old: &mut Step, carry: Carry) {
        if old.form.shows_advanced() {
            self.form.show_advanced();
        }
        self.scroll = old.scroll;
        self.overlay = mem::replace(&mut old.overlay, Overlay::None);
        if carry == Carry::Refreshed {
            self.form.keep_focus(&old.form);
        }
        self.form.keep_typed(&mut old.form, carry);
        if let (Some(ops), Some(kept)) = (&mut self.ops, &mut old.ops) {
            ops.inherit(kept);
        }
        for table in &mut self.tables {
            if let Some(previous) = old.tables.iter_mut().find(|t| t.id() == table.id()) {
                table.inherit(previous);
            }
        }
        if let Some(id) = old.focused_table().map(TableView::id) {
            let at = self.tables.iter().position(|table| table.id() == id);
            self.focus_table(at.or(self.table));
        }
    }

    pub fn set_detection(&mut self, detection: Detection) {
        self.detection = detection;
    }

    pub fn ops(&self) -> Option<&Ops> {
        self.ops.as_ref()
    }

    pub fn ops_mut(&mut self) -> Option<&mut Ops> {
        self.ops.as_mut()
    }

    pub fn tables(&self) -> &[TableView] {
        &self.tables
    }

    pub fn tables_mut(&mut self) -> &mut [TableView] {
        &mut self.tables
    }

    pub fn table_mut(&mut self, id: TableId) -> Option<&mut TableView> {
        self.tables.iter_mut().find(|table| table.id() == id)
    }

    pub fn loads_on_focus(&self, id: TableId) -> bool {
        self.ops.is_none()
            && self
                .tables
                .iter()
                .any(|table| table.id() == id && !table.is_focused())
    }

    pub fn focused_table(&self) -> Option<&TableView> {
        self.table.and_then(|at| self.tables.get(at))
    }

    fn focused_table_mut(&mut self) -> Option<&mut TableView> {
        self.table.and_then(|at| self.tables.get_mut(at))
    }

    fn focus_table(&mut self, at: Option<usize>) {
        let at = at.filter(|at| *at < self.tables.len());
        for (index, table) in self.tables.iter_mut().enumerate() {
            table.set_focus(Some(index) == at);
        }
        self.table = at;
    }

    fn cycle(&mut self, by: Direction) {
        let count = self.tables.len();
        let next = match self.table {
            Some(at) if by == Direction::Forward && at + 1 < count => Some(at + 1),
            Some(at) if by == Direction::Back && at > 0 => Some(at - 1),
            _ if self.form.move_focus(by) => None,
            Some(_) => None,
            None if count == 0 => return,
            None if by == Direction::Forward => Some(0),
            None => Some(count - 1),
        };
        self.focus_table(next);
    }

    pub fn view(&self) -> &StepView {
        &self.view
    }

    pub fn form(&self) -> &Form {
        &self.form
    }

    pub fn refused_only_hidden(&self, next: &Step) -> bool {
        self.form.refused_only_hidden(&next.view.issues, &next.form)
    }

    pub fn has_errors(&self) -> bool {
        self.view
            .issues
            .iter()
            .any(|found| found.level == Level::Error)
    }

    fn has_guide(&self) -> bool {
        self.view
            .blocks
            .iter()
            .any(|block| matches!(block, Block::Guide { .. }))
    }

    fn detect_reason(&self) -> Option<Msg> {
        if self.view.finished() {
            Some(Msg::UiDetectFinished)
        } else if self.view.step == StepId::SourceDetect
            && self.view.blocks.iter().any(|block| {
                matches!(
                    block,
                    Block::Notice {
                        msg: Msg::IssueSourceSystemFixed,
                        ..
                    }
                )
            })
        {
            Some(Msg::UiDetectSourceFixed)
        } else {
            (self.detection == Detection::Held).then_some(Msg::UiDetectUnavailable)
        }
    }

    pub fn context(&self) -> Context {
        match self.overlay {
            Overlay::Cli => Context::StepCli,
            Overlay::Guide(_) => Context::StepGuide,
            Overlay::Detect(_) => Context::StepDetect,
            Overlay::Row(..) => Context::StepRow,
            Overlay::DetectHeld => Context::DetectHeld,
            Overlay::None if self.form.captures_text() => Context::StepText,
            Overlay::None if self.form.focus().is_some() => Context::StepField,
            Overlay::None => match (&self.ops, self.focused_table()) {
                (Some(ops), _) if ops.captures_text() => ops.context(),
                (_, Some(table)) if table.captures_text() => Context::StepFilter,
                (_, Some(_)) => Context::StepTable,
                (Some(ops), None) => ops.context(),
                (None, None) => Context::Step,
            },
        }
    }

    pub fn under(&self) -> Option<Under> {
        if self.context() != Context::StepTable {
            return None;
        }
        Some(match &self.ops {
            Some(ops) => ops.under(table::takes).without(self.ops_idle(ops)),
            None => Under::new(Context::Step, KEYS, table::browses).without(self.step_idle()),
        })
    }

    pub fn idle(&self) -> Idle {
        let context = self.context();
        match &self.ops {
            Some(ops) if context == ops.layout_context() => self.ops_idle(ops),
            None if context == Context::Step => self.step_idle(),
            None if context == Context::StepTable => {
                Idle::of(table::KEYS, |binding| binding.action == TableAction::Open)
            }
            _ => Idle::default(),
        }
    }

    fn offers(&self, action: StepAction) -> bool {
        match action {
            StepAction::Guide => self.has_guide(),
            StepAction::Cli => !self.view.cli.is_empty(),
            StepAction::Detect => {
                self.view.step.detect_side().is_some() && self.detect_reason().is_none()
            }
            StepAction::Test => {
                self.view.test().is_some()
                    || (self.form.is_dirty() && self.view.step.test().is_some())
            }
            StepAction::Next => self.view.nav.next.is_some() || self.form.is_dirty(),
            _ => true,
        }
    }

    fn step_idle(&self) -> Idle {
        Idle::of(KEYS, |binding| !self.offers(binding.action))
    }

    fn ops_idle(&self, ops: &Ops) -> Idle {
        Idle::of(ops.keys(), |binding| {
            binding.action == OpsAction::Step
                && binding.keys.iter().all(|&(code, mods)| {
                    resolve(KEYS, KeyEvent::new(code, mods))
                        .is_some_and(|action| !self.offers(action))
                })
        })
    }

    pub fn captures_text(&self) -> bool {
        match self.overlay {
            Overlay::Detect(_) => true,
            Overlay::Cli | Overlay::Guide(_) | Overlay::Row(..) | Overlay::DetectHeld => false,
            Overlay::None => {
                self.form.captures_text()
                    || self.ops.as_ref().is_some_and(Ops::captures_text)
                    || self.focused_table().is_some_and(TableView::captures_text)
            }
        }
    }

    pub fn paste(&mut self, text: &str) {
        match &mut self.overlay {
            Overlay::Detect(input) => input.paste(text),
            Overlay::Cli | Overlay::Guide(_) | Overlay::Row(..) | Overlay::DetectHeld => {}
            Overlay::None => {
                if self.ops.as_mut().is_some_and(|ops| ops.paste(text)) {
                    return;
                }
                match self.focused_table_mut() {
                    Some(table) => table.paste(text),
                    None => self.form.paste(text),
                }
            }
        }
    }

    pub fn handle(&mut self, event: KeyEvent) -> Handled {
        if !matches!(self.overlay, Overlay::None) && matches(QUIT, event) {
            return Handled::Ignored;
        }
        match &mut self.overlay {
            Overlay::Cli | Overlay::DetectHeld => {
                self.overlay = Overlay::None;
                return Handled::Consumed;
            }
            Overlay::Guide(scroll) | Overlay::Row(_, scroll) => {
                let page = i32::from(scroll.page.max(1));
                match resolve(KEYS, event) {
                    Some(StepAction::Up) => scroll.by(-1),
                    Some(StepAction::Down) => scroll.by(1),
                    Some(StepAction::PageUp) => scroll.by(-page),
                    Some(StepAction::PageDown) => scroll.by(page),
                    _ => self.overlay = Overlay::None,
                }
                return Handled::Consumed;
            }
            Overlay::Detect(input) => {
                return match resolve(DETECT_KEYS, event) {
                    Some(OverlayAction::Run) => {
                        let input: Box<str> = input.value().trim().into();
                        if self.detect_reason().is_some() {
                            self.overlay = Overlay::DetectHeld;
                            return Handled::Consumed;
                        }
                        self.overlay = Overlay::None;
                        match self.view.step.detect_side() {
                            Some(side) if !input.is_empty() => {
                                self.scroll = 0;
                                Handled::Command(Command::Detect { input, side })
                            }
                            _ => Handled::Consumed,
                        }
                    }
                    Some(OverlayAction::Close) => {
                        self.overlay = Overlay::None;
                        Handled::Consumed
                    }
                    None => {
                        input.handle(event);
                        Handled::Consumed
                    }
                };
            }
            Overlay::None => {}
        }
        if self.form.focus().is_some() {
            return self.edit(event);
        }
        let goto = self.ops.as_ref().is_some_and(Ops::captures_text);
        if !goto && let Some(handled) = self.open_row(event) {
            return handled;
        }
        if !goto
            && self
                .focused_table_mut()
                .is_some_and(|table| table.handle(event))
        {
            return Handled::Consumed;
        }
        if let Some(handled) = self
            .ops
            .as_mut()
            .and_then(|ops| ops.handle(&self.view, event))
        {
            return handled;
        }
        let Some(action) = resolve(KEYS, event) else {
            return Handled::Ignored;
        };
        match action {
            StepAction::Next => return self.leave(Then::Next),
            StepAction::Back => return self.leave(Then::Back),
            StepAction::Save => return self.save(Then::Stay),
            StepAction::Fields => self.cycle(Direction::Forward),
            StepAction::FieldsBack => self.cycle(Direction::Back),
            StepAction::Advanced => {
                self.form.toggle_advanced();
                if self.form.focus().is_some() {
                    self.focus_table(None);
                }
            }
            StepAction::Guide => {
                if !self.has_guide() {
                    return Handled::Ignored;
                }
                self.overlay = Overlay::Guide(Scroll::default());
            }
            StepAction::Cli => {
                if self.view.cli.is_empty() {
                    return Handled::Ignored;
                }
                self.overlay = Overlay::Cli;
            }
            StepAction::Detect => {
                if self.view.step.detect_side().is_none() {
                    return Handled::Ignored;
                }
                self.overlay = match self.detect_reason() {
                    None => Overlay::Detect(Input::default()),
                    Some(_) => Overlay::DetectHeld,
                };
            }
            StepAction::Test => return self.test(),
            StepAction::Discover => return self.discover(),
            StepAction::Up => self.scroll_by(-1),
            StepAction::Down => self.scroll_by(1),
            StepAction::PageUp => self.scroll_by(-i32::from(self.height.max(1))),
            StepAction::PageDown => self.scroll_by(i32::from(self.height.max(1))),
        }
        Handled::Consumed
    }

    fn open_row(&mut self, event: KeyEvent) -> Option<Handled> {
        self.ops.as_ref()?;
        let table = self
            .focused_table()
            .filter(|table| !table.captures_text())?;
        if resolve(table::KEYS, event) != Some(TableAction::Open) {
            return None;
        }
        let row = table.current()?;
        match table.id() {
            TableId::Accounts | TableId::Dashboard => Some(Handled::Command(Command::OpenAccount(
                AccountRef::Id(AccountId::new(row.id.cast_signed())),
            ))),
            id => {
                self.overlay = Overlay::Row(Box::new((id, row.clone())), Scroll::default());
                Some(Handled::Consumed)
            }
        }
    }

    fn edit(&mut self, event: KeyEvent) -> Handled {
        let lines = self
            .form
            .focused()
            .is_some_and(|row| matches!(row.editor, Editor::Lines { .. }));
        if lines && self.form.handle(event) {
            return Handled::Consumed;
        }
        match resolve(EDIT_KEYS, event) {
            Some(EditAction::Next) => self.leave(Then::Next),
            Some(EditAction::Leave) => {
                self.form.blur();
                Handled::Consumed
            }
            Some(EditAction::Save) => self.save(Then::Stay),
            Some(EditAction::Field) => self.next_field(Direction::Forward, event),
            Some(EditAction::FieldBack) => self.next_field(Direction::Back, event),
            None if self.form.handle(event) => Handled::Consumed,
            None => Handled::Ignored,
        }
    }

    fn next_field(&mut self, by: Direction, event: KeyEvent) -> Handled {
        let from = self.form.focus();
        self.form.move_focus(by);
        let wrapped = match (from, self.form.focus(), by) {
            (Some(from), Some(to), Direction::Forward) => to <= from,
            (Some(from), Some(to), Direction::Back) => to >= from,
            _ => false,
        };
        let tabbed = matches!(event.code, KeyCode::Tab | KeyCode::BackTab);
        if wrapped && tabbed && !self.tables.is_empty() {
            self.form.blur();
            let at = match by {
                Direction::Forward => 0,
                Direction::Back => self.tables.len() - 1,
            };
            self.focus_table(Some(at));
        }
        Handled::Consumed
    }

    fn save(&mut self, then: Then) -> Handled {
        Handled::Command(self.save_command(then))
    }

    pub fn save_command(&mut self, then: Then) -> Command {
        Command::Save {
            edits: self.form.edits(),
            then,
        }
    }

    fn leave(&mut self, then: Then) -> Handled {
        if self.form.is_dirty() {
            return self.save(then);
        }
        self.go(then).map_or(Handled::Consumed, Handled::Command)
    }

    fn discover(&mut self) -> Handled {
        match find(&self.view, ActionId::Discover) {
            None => Handled::Ignored,
            Some(found) if !found.enabled => Handled::Command(Command::Unavailable(*found)),
            Some(_) if self.form.is_dirty() => self.save(Then::Discover),
            Some(_) => self
                .go(Then::Discover)
                .map_or(Handled::Consumed, Handled::Command),
        }
    }

    fn test(&mut self) -> Handled {
        if self.view.step.test().is_none() {
            return Handled::Ignored;
        }
        if self.form.is_dirty() {
            return self.save(Then::Test);
        }
        self.go(Then::Test)
            .map_or(Handled::Ignored, Handled::Command)
    }

    pub fn go(&self, then: Then) -> Option<Command> {
        match then {
            Then::Stay => None,
            Then::Test => self.view.test().map(Command::Test),
            Then::Next => self.view.nav.next.map(Command::Go),
            Then::Back => Some(self.view.nav.back.map_or(Command::Leave, Command::Go)),
            Then::Discover => find(&self.view, ActionId::Discover)
                .filter(|found| found.enabled)
                .map(|_| Command::Action {
                    action: ActionId::Discover,
                    on: ActionOn::Project,
                }),
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let max = self.lines.saturating_sub(usize::from(self.height));
        let max = i32::try_from(max).unwrap_or(i32::MAX);
        let next = (i32::from(self.scroll) + delta).clamp(0, max);
        self.scroll = u16::try_from(next).unwrap_or(self.scroll);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/step/tests.rs"]
mod tests;
