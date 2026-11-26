/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod actions;
mod keyboard;
mod runner;
mod tables;
mod watch;

use std::fmt::Write;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ratatui::Frame;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout};
use ratatui::widgets::Block;
use vandelay_migrate::flow::api::{
    AccountRef, ActionChoice, Actor, ApiError, ApiErrorKind, Request, Response,
};
use vandelay_migrate::flow::event::PromptView;
use vandelay_migrate::flow::id::{ActionId, StepId, TableId};
use vandelay_migrate::flow::msg::{Arg, Msg as FlowMsg};
use vandelay_migrate::flow::session::Session;
use vandelay_migrate::flow::view::{Level as IssueLevel, StepView};
use vandelay_migrate::project::ProjectDir;
use zeroize::Zeroizing;

use crate::exec::{Slot, SlotTable, Ticket};
use crate::hold::Hold;
use crate::job::{Bound, Job, JobOutput, StartCall};
use crate::keymap::{
    Context, GlobalAction, Idle, Key, Under, code, ctrl, global, is_text, matches, resolve,
};
use crate::launch::{Launch, Opening};
use crate::msg::{Effect, Effects, Msg};
use crate::screens::dialog::QUIT_KEY;
use crate::screens::dialog::bulk::Bulk;
use crate::screens::ops;
use crate::screens::ops::Picks;
use crate::screens::ops::preview::Failure;
use crate::screens::project::{Project, Shows};
use crate::screens::start::{Command, Place, Start, scope_label};
use crate::screens::step::{Command as StepCommand, Handled, Step};
use crate::text::LOCALE;
use crate::theme::{Level, Theme};
use crate::widgets::chrome::{Detail, FlashSlot, HelpScroll, header};
use crate::widgets::spinner;
use crate::widgets::table::TableView;

use self::keyboard::Keyboard;
use self::runner::{Dialog, Leave, Pending, Refresh, STARTING};
use self::tables::TableEmbed;
use self::watch::{Notice, Watching};

const PANICKED: &str = "internal error: the request did not finish";
const LOG_FAILED: &str = "cannot read the account log: ";
const NOT_CONFIRMED: &str = "not sent: the action still has to be confirmed; press its key again";
const NOT_OPENED: &str = "not opened while you type; ask again when done";
const KEY_IGNORED: &str = "key ignored, the screen had just changed: press it again";
const TOGGLED: &str = " sent";
const TESTING: &str = "testing the connection";
const DROPPED: &str = "dropped input that no longer applies: ";
const SAVED_DROPPED: &str = "saved; ";
const FIELD_SEPARATOR: &str = ", ";
const WAITING: &str = " put off, asked again when you change screens │ ";
const COMMIT_KEYS: &[Key] = &[code(KeyCode::Enter), ctrl('s')];
const CANCEL_KEY: &[Key] = &[code(KeyCode::Esc)];

#[derive(Clone, Copy, PartialEq, Eq)]
struct Focus {
    context: Context,
    step: Option<StepId>,
    dialog: bool,
    row: Option<(u64, bool)>,
    pauses: Option<bool>,
}

pub enum Screen {
    Start(Start),
    Project(Project),
}

pub struct App {
    pub slots: SlotTable,
    pub dirty: bool,
    pub quit: bool,
    pub theme: Theme,
    pub flash: FlashSlot,
    pub screen: Screen,
    start: Arc<Session>,
    actor: Arc<Actor>,
    opening: Opening,
    help: bool,
    help_scroll: HelpScroll,
    tick: u64,
    next_frame: Option<Instant>,
    title: String,
    root: Option<PathBuf>,
    key_file: Option<PathBuf>,
    dialog: Option<Dialog>,
    leaving: Option<Leave>,
    pending: Option<Pending>,
    last: Option<Pending>,
    farewell: Option<Box<str>>,
    generation: u32,
    embedding: bool,
    refresh: Refresh,
    attach_failures: u32,
    table_embed: TableEmbed,
    prompts: Vec<PromptView>,
    hidden: Vec<u64>,
    dropped: String,
    answering: Option<u64>,
    acting: Option<Ticket>,
    watching: Watching,
    keyboard: Keyboard,
    typing: bool,
}

impl App {
    pub fn new(launch: Launch) -> App {
        let Launch {
            opening,
            palette,
            actor,
            key_file,
        } = launch;
        let (root, place) = match &opening {
            Opening::Root(root) => (Some(root.clone()), Place::Root(root.clone())),
            Opening::Project(dir) => (None, Place::Fixed(dir.clone())),
        };
        let start = Session::new(root.clone());
        App {
            slots: SlotTable::default(),
            dirty: true,
            quit: false,
            theme: Theme::new(palette),
            flash: FlashSlot::default(),
            screen: Screen::Start(Start::new(place)),
            start: Arc::new(start),
            actor: Arc::new(actor),
            opening,
            help: false,
            help_scroll: HelpScroll::default(),
            tick: 0,
            next_frame: None,
            title: String::new(),
            root,
            key_file,
            dialog: None,
            leaving: None,
            pending: None,
            last: None,
            farewell: None,
            generation: 0,
            embedding: false,
            refresh: Refresh::default(),
            attach_failures: 0,
            table_embed: TableEmbed::Allowed,
            prompts: Vec::new(),
            hidden: Vec::new(),
            dropped: String::new(),
            answering: None,
            acting: None,
            watching: Watching::default(),
            keyboard: Keyboard::default(),
            typing: false,
        }
    }

    pub fn farewell(&mut self) -> Option<Box<str>> {
        self.farewell.take()
    }

    pub fn start(&mut self, fx: &mut Effects, now: Instant) {
        match &self.opening {
            Opening::Root(_) => self.list(fx, now),
            Opening::Project(dir) if ProjectDir::new(dir).plan().exists() => {
                let dir = dir.clone();
                if let Screen::Start(start) = &mut self.screen {
                    start.opening();
                }
                self.bind(fx, StartCall::Open { dir }, now);
            }
            Opening::Project(_) => {}
        }
    }

    pub fn context(&self) -> Context {
        match &self.dialog {
            Some(Dialog::Unlock(_)) => return Context::Unlock,
            Some(Dialog::Quit(_)) => return Context::Quit,
            Some(Dialog::Confirm(confirm)) => return confirm.context(),
            Some(Dialog::Bulk(_)) => return Context::Bulk,
            Some(Dialog::Choice(_)) => return Context::Choice,
            Some(Dialog::Prompt(_)) => return Context::Prompt,
            Some(Dialog::Downloads(downloads)) => return downloads.context(),
            None => {}
        }
        match &self.screen {
            Screen::Start(start) => start.context(),
            Screen::Project(project) => project.context(),
        }
    }

    fn under(&self) -> Option<Under> {
        match (&self.dialog, &self.screen) {
            (None, Screen::Project(project)) => project.step().and_then(Step::under),
            _ => None,
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let log = match &self.screen {
            Screen::Project(project) => project.log_deadline(),
            Screen::Start(_) => None,
        };
        [
            self.flash.deadline(),
            self.next_frame,
            self.refresh_deadline(),
            log,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn drawn(&mut self, now: Instant) {
        self.keyboard.drawn(now);
    }

    pub fn update(&mut self, msg: Msg, fx: &mut Effects, now: Instant) {
        let focus = (!matches!(msg, Msg::Input(_))).then(|| self.focus());
        if let Msg::Done(ticket, _) | Msg::JobPanicked(ticket) = &msg
            && self.acting.as_ref() == Some(ticket)
        {
            self.acting = None;
        }
        match msg {
            Msg::Input(Event::Key(event)) => {
                self.key(event, fx, now);
                self.typing = self.context().captures_text() && !matches(COMMIT_KEYS, event);
            }
            Msg::Input(Event::Paste(text)) => {
                self.paste(&Zeroizing::new(text), now);
                self.typing = self.context().captures_text();
            }
            Msg::Input(_) => {}
            Msg::Done(ticket, output) => {
                if self.slots.is_current(&ticket) {
                    self.done(ticket, output, fx, now);
                } else {
                    if ticket.slot == Slot::Step
                        && let JobOutput::Response(Err(error)) = &output
                        && error.confirmation().is_some()
                    {
                        self.flash.set(Level::Warn, NOT_CONFIRMED, now);
                    }
                    if ticket.slot == Slot::Step
                        && let JobOutput::Response(Ok(response)) = &output
                        && let Response::File(file) = &**response
                    {
                        self.flash_written(file, now);
                    }
                    self.discard(output, fx);
                }
            }
            Msg::JobPanicked(ticket) if ticket.slot == Slot::Log => {
                if self.slots.is_current(&ticket) {
                    self.log_failed(PANICKED.into(), now);
                }
            }
            Msg::JobPanicked(ticket) if ticket.slot == Slot::Preview => {
                if self.slots.is_current(&ticket)
                    && let Screen::Project(project) = &mut self.screen
                {
                    project.preview_failed(Failure::Final(PANICKED.into()), now);
                }
            }
            Msg::JobPanicked(ticket) if ticket.slot == Slot::Prompt => {
                if self.slots.is_current(&ticket) {
                    self.prompt_failed(PANICKED, now);
                }
            }
            Msg::JobPanicked(ticket) => {
                if self.slots.is_current(&ticket) {
                    if ticket.slot == Slot::Step {
                        self.last = None;
                    }
                    self.abandon(ticket.slot);
                    self.flash.set(Level::Error, PANICKED, now);
                }
            }
            Msg::Subscribed(generation, seq) => self.subscribed(generation, seq, fx, now),
            Msg::Stream(generation, event) => self.stream(generation, *event, fx, now),
            Msg::StreamEnded(generation) => self.stream_ended(generation, fx, now),
            Msg::Tick(_) | Msg::InputFailed(_) => {}
        }
        self.flush_refresh(fx, now);
        self.flash.expire(now);
        self.animate(now);
        self.follow(fx, now);
        self.inspect(fx, now);
        self.pump(fx, now);
        self.offer_prompt();
        if let Some(before) = focus {
            self.focus_moved(before, now);
        }
        self.dirty = true;
    }

    fn focus(&self) -> Focus {
        let context = self.context();
        let (mut step, mut row, mut pauses) = (None, None, None);
        if let Screen::Project(project) = &self.screen
            && let Some(view) = project.view()
        {
            step = Some(view.step);
            if matches!(
                context,
                Context::StepTable | Context::Dashboard | Context::Account
            ) {
                row = project
                    .step()
                    .and_then(Step::focused_table)
                    .and_then(TableView::current)
                    .map(|row| (row.id, row.selected));
                pauses = ops::find(view, ActionId::Pause).map(|found| found.enabled);
            }
        }
        Focus {
            context,
            step,
            dialog: self.dialog.is_some(),
            row,
            pauses,
        }
    }

    fn focus_moved(&mut self, before: Focus, now: Instant) {
        let after = self.focus();
        let same_input =
            before.dialog && after.context == before.context && after.context.captures_text();
        if after == before || same_input {
            return;
        }
        if after.dialog {
            self.help = false;
        }
        if after.dialog || before.dialog || (self.typing && before.context.captures_text()) {
            self.keyboard.until_settled();
        } else {
            self.keyboard.until_drawn(now);
        }
    }

    fn only_leaving(&self) -> bool {
        self.leaving.is_some() && !matches!(self.dialog, Some(Dialog::Quit(_)))
    }

    fn paste(&mut self, text: &str, now: Instant) {
        if self.only_leaving() {
            return;
        }
        if !self.keyboard.takes(now) {
            self.key_ignored(now);
            return;
        }
        if self.dialog_paste(text) {
            return;
        }
        match &mut self.screen {
            Screen::Start(start) => start.paste(text),
            Screen::Project(project) => project.paste(text),
        }
    }

    fn key_ignored(&mut self, now: Instant) {
        let warned = self
            .flash
            .get()
            .is_some_and(|flash| matches!(flash.level, Level::Warn | Level::Error));
        if !warned {
            self.flash.set(Level::Info, KEY_IGNORED, now);
        }
    }

    fn animate(&mut self, now: Instant) {
        let loading = match (&self.dialog, &self.screen) {
            (Some(Dialog::Unlock(unlock)), _) => unlock.is_busy(),
            (_, Screen::Start(start)) => start.is_loading(),
            (_, Screen::Project(project)) => project.is_loading(),
        };
        self.next_frame = match (loading, self.next_frame) {
            (false, _) => None,
            (true, Some(at)) if at > now => Some(at),
            (true, _) => {
                self.tick = self.tick.wrapping_add(1);
                Some(now + spinner::FRAME)
            }
        };
    }

    fn key(&mut self, event: KeyEvent, fx: &mut Effects, now: Instant) {
        if self.help {
            self.flash.unpin(now);
            self.help = self.help_scroll.scroll(event);
            return;
        }
        if self.only_leaving() {
            if !(self.context().captures_text() && is_text(event))
                && resolve(global::KEYS, event) == Some(GlobalAction::Quit)
            {
                self.leave(Leave::Quit, fx);
            }
            return;
        }
        let escapes =
            matches(QUIT_KEY, event) || (self.dialog.is_some() && matches(CANCEL_KEY, event));
        if !escapes && !self.keyboard.takes(now) {
            self.key_ignored(now);
            return;
        }
        self.flash.unpin(now);
        let captured = self.dialog.is_some() && self.context().captures_text();
        if self.dialog_key(event, fx) {
            if captured && self.dialog.is_none() {
                self.keyboard.until_drawn(now);
            }
            return;
        }
        let context = self.context();
        let typed = context.captures_text() && is_text(event);
        match &mut self.screen {
            Screen::Start(start) => {
                if let Some(command) = start.handle(event) {
                    self.command(command, fx, now);
                    return;
                }
            }
            Screen::Project(project) => match project.handle(event) {
                Handled::Command(command) => {
                    self.step_command(command, fx, now);
                    return;
                }
                Handled::Consumed => return,
                Handled::Ignored => {}
            },
        }
        if typed {
            return;
        }
        match resolve(global::KEYS, event) {
            Some(GlobalAction::Help) => {
                self.help = true;
                self.help_scroll = HelpScroll::default();
            }
            Some(GlobalAction::ToggleTheme) => self.theme = Theme::new(self.theme.palette.next()),
            Some(GlobalAction::Quit) => {
                if !self.leave(Leave::Quit, fx) {
                    fx.push(Effect::Quit);
                }
            }
            Some(GlobalAction::Back) => self.back(fx, now),
            None => {}
        }
    }

    fn back(&mut self, fx: &mut Effects, now: Instant) {
        if !matches!(self.screen, Screen::Project(_)) || self.leave(Leave::Back, fx) {
            return;
        }
        self.go_back(fx, now);
    }

    fn go_back(&mut self, fx: &mut Effects, now: Instant) {
        if !matches!(self.screen, Screen::Project(_)) {
            return;
        }
        self.slots.bump(Slot::Step);
        self.slots.bump(Slot::Resolve);
        self.slots.bump(Slot::Runner);
        self.slots.bump(Slot::Refresh);
        self.pending = None;
        self.last = None;
        self.embedding = false;
        self.refresh = Refresh::default();
        self.attach_failures = 0;
        self.table_embed = TableEmbed::Allowed;
        self.slots.bump(Slot::Log);
        self.slots.bump(Slot::Preview);
        self.forget_prompts();
        self.watching.clear();
        self.dialog = None;
        let place = match &self.opening {
            Opening::Root(root) => Place::Root(root.clone()),
            Opening::Project(_) => {
                self.say_farewell();
                fx.push(Effect::Quit);
                return;
            }
        };
        self.screen = Screen::Start(Start::new(place));
        self.list(fx, now);
    }

    fn command(&mut self, command: Command, fx: &mut Effects, now: Instant) {
        match command {
            Command::None => {}
            Command::Reload => self.start(fx, now),
            Command::Open(_) | Command::Create(..) if self.binding() => {}
            Command::Open(dir) => self.bind(fx, StartCall::Open { dir }, now),
            Command::Create(dir, scope) => self.bind(fx, StartCall::Create { dir, scope }, now),
            Command::Cancel => {
                if matches!(self.opening, Opening::Project(_)) {
                    fx.push(Effect::Quit);
                }
            }
        }
    }

    fn step_command(&mut self, command: StepCommand, fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        let (request, then) = match command {
            StepCommand::Leave => {
                self.back(fx, now);
                return;
            }
            StepCommand::Unavailable(_) | StepCommand::Action { .. } if project.finished() => {
                self.flash
                    .set(Level::Info, FlowMsg::ErrorProjectFinished.text(LOCALE), now);
                return;
            }
            StepCommand::Unavailable(shown) => {
                self.unavailable(&shown, now);
                return;
            }
            _ if self.embedding => {
                self.flash.set(Level::Info, STARTING, now);
                return;
            }
            StepCommand::Go(step) => (Request::Step { step }, None),
            StepCommand::Save { .. } | StepCommand::Detect { .. } | StepCommand::Test(_)
                if project.is_loading() =>
            {
                return;
            }
            StepCommand::Test(what) => {
                self.flash.set(Level::Info, TESTING, now);
                (Request::Test { what }, None)
            }
            StepCommand::Save { edits, then } => {
                let Some(view) = project.view() else {
                    return;
                };
                let step = view.step;
                if !matches!(project.hold(), Hold::Free(_))
                    && let Some(selected) = view.untick_asks(&edits)
                {
                    let staying = view.untick_staying();
                    self.dialog = Some(Dialog::Bulk(Bulk::untick(
                        step, edits, then, selected, staying,
                    )));
                    self.keyboard.until_settled();
                    return;
                }
                (Request::Edit { step, edits }, Some(then))
            }
            StepCommand::Detect { input, side } => (Request::Detect { input, side }, None),
            StepCommand::Action { action, on } if project.is_loading() || self.action_out() => {
                self.not_sent(action, &on, now);
                return;
            }
            StepCommand::Action { action, on } => {
                let Err(on) = self.choose(action, on) else {
                    return;
                };
                if matches!(action, ActionId::Pause | ActionId::Resume) {
                    let mut out = String::new();
                    let _ = write!(out, "{}{TOGGLED}", action.label().text(LOCALE));
                    self.flash.set(Level::Info, out, now);
                }
                (
                    Request::Action {
                        action,
                        on,
                        choice: ActionChoice::None,
                        confirm: None,
                    },
                    None,
                )
            }
            StepCommand::OpenAccount(id) => (Request::Account { id }, None),
            StepCommand::Downloads => {
                self.open_downloads();
                return;
            }
        };
        if matches!(request, Request::Step { .. } | Request::Account { .. }) {
            self.table_embed.navigated();
            self.hidden.clear();
        }
        self.send(request, then, fx);
        self.animate(now);
    }

    fn shown(&mut self, view: Box<StepView>, fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        if self.typing
            && project.context().captures_text()
            && project.view().is_some_and(|shown| shown.step != view.step)
        {
            project.idle();
            self.flash.set(Level::Warn, NOT_OPENED, now);
            return;
        }
        if project.view().is_some_and(|shown| shown.step != view.step) {
            self.flash.clear_if(actions::points_at_checks);
        }
        let account = project.account();
        let shows = project.show(view);
        if project.account() != account {
            self.slots.bump(Slot::Log);
            self.slots.bump(Slot::Preview);
        }
        let then = match shows {
            Shows::Saved(then) => then,
            Shows::Hidden(then) => {
                let refused = project
                    .view()
                    .map_or(&[][..], |view| view.issues.as_slice());
                for field in refused
                    .iter()
                    .filter(|issue| issue.level == IssueLevel::Error)
                    .filter_map(|issue| issue.field)
                {
                    if !self.dropped.is_empty() {
                        self.dropped.push_str(FIELD_SEPARATOR);
                    }
                    self.dropped.push_str(field.spec().label.text(LOCALE));
                }
                let mut out = String::with_capacity(DROPPED.len() + self.dropped.len());
                out.push_str(DROPPED);
                out.push_str(&self.dropped);
                self.flash.set(Level::Warn, out, now);
                if let Some(command) = project.step_mut().map(|step| step.save_command(then)) {
                    self.step_command(command, fx, now);
                }
                return;
            }
            Shows::Opened | Shows::Rejected => {
                self.dropped.clear();
                return;
            }
        };
        if self.dropped.is_empty() {
            let saved = project.view().map_or(FlowMsg::UiSaved, StepView::saved_msg);
            self.flash.set(Level::Ok, saved.text(LOCALE), now);
            if let Some(table) = project
                .step_mut()
                .and_then(|step| step.table_mut(TableId::Accounts))
            {
                table.announce_count();
            }
        } else {
            let dropped = mem::take(&mut self.dropped);
            let mut out =
                String::with_capacity(SAVED_DROPPED.len() + DROPPED.len() + dropped.len());
            out.push_str(SAVED_DROPPED);
            out.push_str(DROPPED);
            out.push_str(&dropped);
            self.flash.set(Level::Warn, out, now);
        }
        let warned = project.view().is_some_and(|view| {
            view.issues
                .iter()
                .any(|found| found.msg == FlowMsg::IssueApplyWarning)
        });
        if let Some(command) = project.step().and_then(|step| step.go(then))
            && !warned
        {
            self.step_command(command, fx, now);
        }
    }

    fn binding(&self) -> bool {
        matches!(&self.screen, Screen::Start(start) if start.is_loading())
    }

    fn list(&mut self, fx: &mut Effects, now: Instant) {
        if let Screen::Start(start) = &mut self.screen {
            start.set_loading(true);
        }
        let ticket = self.slots.start(Slot::Projects);
        fx.spawn(
            ticket,
            Job::Start {
                session: Arc::clone(&self.start),
                call: StartCall::Projects,
            },
        );
        self.animate(now);
    }

    fn bind(&mut self, fx: &mut Effects, call: StartCall, now: Instant) {
        if let Screen::Start(start) = &mut self.screen {
            start.set_loading(true);
        }
        let ticket = self.slots.start(Slot::Bind);
        fx.spawn(
            ticket,
            Job::Start {
                session: Arc::clone(&self.start),
                call,
            },
        );
        self.animate(now);
    }

    fn settle(&mut self, slot: Slot) {
        if let (Slot::Projects | Slot::Bind, Screen::Start(start)) = (slot, &mut self.screen) {
            start.set_loading(false);
        }
    }

    fn abandon(&mut self, slot: Slot) {
        self.settle(slot);
        match (slot, &mut self.screen) {
            (Slot::Step, Screen::Project(project)) => project.failed(),
            (Slot::Table(id), Screen::Project(project)) => project.table_failed(id, PANICKED),
            (Slot::Count(id), Screen::Project(project)) => {
                project.counted(id, None);
            }
            _ => {}
        }
        if slot == Slot::Runner && self.embedding {
            self.embedding = false;
            match &mut self.dialog {
                Some(Dialog::Unlock(unlock)) => unlock.failed(PANICKED),
                Some(
                    Dialog::Quit(_)
                    | Dialog::Confirm(_)
                    | Dialog::Bulk(_)
                    | Dialog::Choice(_)
                    | Dialog::Prompt(_)
                    | Dialog::Downloads(_),
                )
                | None => {
                    if let Screen::Project(project) = &mut self.screen {
                        project.failed();
                    }
                }
            }
        }
        if slot == Slot::Refresh {
            self.refresh.settled();
        }
    }

    fn done(&mut self, ticket: Ticket, output: JobOutput, fx: &mut Effects, now: Instant) {
        if ticket.slot == Slot::Refresh {
            self.refreshed(output);
            return;
        }
        if ticket.slot == Slot::Prompt {
            match output {
                JobOutput::Response(Err(error)) | JobOutput::Lost(error) => {
                    self.answered_prompt(Some(&error), now);
                }
                _ => self.answered_prompt(None, now),
            }
            return;
        }
        let asked = match (&output, ticket.slot) {
            (JobOutput::Response(Ok(_)), Slot::Step) => self.last.take().map(|last| last.request),
            _ => None,
        };
        match output {
            JobOutput::Bound(Ok(bound)) => {
                self.settle(ticket.slot);
                self.opened(*bound, fx);
            }
            JobOutput::Response(Ok(response)) => {
                self.settle(ticket.slot);
                match (*response, &mut self.screen) {
                    (Response::Projects(entries), Screen::Start(start)) => start.listed(entries),
                    (Response::Step(view), Screen::Project(_)) => {
                        let checks = match asked {
                            Some(Request::Test { .. }) => Some(view.step),
                            _ => None,
                        };
                        self.shown(view, fx, now);
                        if let Some(step) = checks {
                            self.tested(step, now);
                        }
                    }
                    (Response::Accepted { tasks, .. }, Screen::Project(_))
                        if ticket.slot == Slot::Step =>
                    {
                        let copies = self.copies_from_preflight(asked.as_ref());
                        if let Some(Request::Action { action, .. }) = asked {
                            let started = self.watching.started(action, &tasks);
                            self.notify(started, now);
                        }
                        self.answered(&[], fx, now);
                        if copies {
                            self.step_command(StepCommand::Go(StepId::Dashboard), fx, now);
                        }
                    }
                    (Response::Done { warnings }, Screen::Project(_))
                        if ticket.slot == Slot::Step =>
                    {
                        let copies =
                            warnings.is_empty() && self.copies_from_preflight(asked.as_ref());
                        if let Some(Request::Action { action, .. }) = asked
                            && warnings.is_empty()
                            && !matches!(action, ActionId::Pause | ActionId::Resume)
                        {
                            self.notify(Notice::done(action), now);
                        }
                        self.answered(&warnings, fx, now);
                        if copies {
                            self.step_command(StepCommand::Go(StepId::Dashboard), fx, now);
                        }
                    }
                    (Response::File(file), Screen::Project(_)) if ticket.slot == Slot::Step => {
                        self.downloaded(file, now);
                    }
                    (Response::Log { lines, next }, Screen::Project(project))
                        if ticket.slot == Slot::Log =>
                    {
                        project.logged(lines, next, now);
                    }
                    (Response::Inspect(text), Screen::Project(project))
                        if ticket.slot == Slot::Preview =>
                    {
                        project.previewed(text);
                    }
                    (Response::Page(page), Screen::Project(project))
                        if matches!(ticket.slot, Slot::Table(_)) =>
                    {
                        project.page(*page);
                    }
                    (Response::Page(page), Screen::Project(project))
                        if let Slot::Count(id) = ticket.slot =>
                    {
                        if let Some(count) = project.counted(id, Some(page.total))
                            && self
                                .flash
                                .get()
                                .is_some_and(|shown| *shown.text == *FlowMsg::UiSaved.text(LOCALE))
                        {
                            let saved =
                                FlowMsg::UiSavedSelection.render(LOCALE, &[Arg::Count(count)]);
                            self.flash.set(Level::Ok, saved, now);
                        }
                    }
                    (Response::Accepted { .. }, Screen::Project(_))
                        if ticket.slot == Slot::Select =>
                    {
                        self.warned(&[], fx, now);
                    }
                    (Response::Done { warnings }, Screen::Project(_))
                        if ticket.slot == Slot::Select =>
                    {
                        self.warned(&warnings, fx, now);
                    }
                    (_, Screen::Project(project)) if ticket.slot == Slot::Step => project.failed(),
                    _ => {}
                }
            }
            JobOutput::Response(Err(error)) | JobOutput::Lost(error)
                if ticket.slot == Slot::Log =>
            {
                let out = error.msg.render(LOCALE, &error.args);
                self.log_failed(out.into(), now);
            }
            JobOutput::Response(Err(error)) if ticket.slot == Slot::Preview => {
                self.preview_refused(&error, fx, now);
            }
            JobOutput::Lost(error) if ticket.slot == Slot::Preview => {
                if let Screen::Project(project) = &mut self.screen {
                    let out = error.msg.render(LOCALE, &error.args);
                    project.preview_failed(Failure::Lost(out.into_boxed_str()), now);
                }
            }
            JobOutput::Response(Err(_)) | JobOutput::Lost(_)
                if let Slot::Count(id) = ticket.slot =>
            {
                if let Screen::Project(project) = &mut self.screen {
                    project.counted(id, None);
                }
            }
            JobOutput::Response(Err(error))
                if ticket.slot == Slot::Step && self.refused(&error, fx, now) => {}
            JobOutput::Response(Err(error)) if let Slot::Table(id) = ticket.slot => {
                self.table_failed(id, &error, fx, now);
            }
            JobOutput::Lost(_) if matches!(ticket.slot, Slot::Table(_) | Slot::Select) => {
                self.table_lost(ticket.slot, now);
            }
            JobOutput::Response(Err(error))
                if ticket.slot == Slot::Select && error.msg == FlowMsg::ErrorNeedsRunner =>
            {
                self.select_needs_runner(fx, now);
            }
            JobOutput::Bound(Err(error)) | JobOutput::Response(Err(error)) => {
                if ticket.slot == Slot::Step {
                    self.last = None;
                }
                self.abandon(ticket.slot);
                self.failed(&error, now);
            }
            JobOutput::Lost(_) => self.lost(fx, now),
            JobOutput::Resolved(Ok(resolved)) => self.resolved(*resolved, fx),
            JobOutput::Resolved(Err(error)) => {
                self.pending = None;
                self.abandon(Slot::Step);
                self.failed(&error, now);
            }
            JobOutput::Embedded(result) => self.embedded(result, fx, now),
            JobOutput::QuietStop(result) => self.quiet_stopped(result, fx),
            JobOutput::Joined(result) => self.joined(result, fx, now),
        }
    }

    fn log_failed(&mut self, error: Box<str>, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        if let Some(error) = project.log_failed(error, now) {
            let mut flash = String::with_capacity(LOG_FAILED.len() + error.len());
            flash.push_str(LOG_FAILED);
            flash.push_str(error);
            self.flash.set(Level::Error, flash, now);
        }
    }

    fn follow(&mut self, fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        let Some((account, after)) = project.poll_log(now) else {
            return;
        };
        let backend = Arc::clone(project.backend());
        let ticket = self.slots.start(Slot::Log);
        fx.spawn(
            ticket,
            Job::Request {
                backend,
                actor: Arc::clone(&self.actor),
                request: Box::new(Request::AccountLog {
                    id: AccountRef::Id(account),
                    after,
                }),
            },
        );
    }

    fn preview_refused(&mut self, error: &ApiError, fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        let failure = match (project.hold(), error.msg, error.kind) {
            (_, _, ApiErrorKind::Busy) => Failure::Busy,
            (Hold::Free(vault), FlowMsg::ErrorNeedsRunner, _)
                if self.table_embed == TableEmbed::Allowed =>
            {
                project.preview_failed(Failure::NoRunner, now);
                self.start_embed(vault, fx, now);
                return;
            }
            _ => {
                let out = error.msg.render(LOCALE, &error.args);
                Failure::Final(out.into_boxed_str())
            }
        };
        project.preview_failed(failure, now);
    }

    fn inspect(&mut self, fx: &mut Effects, now: Instant) {
        let Screen::Project(project) = &mut self.screen else {
            return;
        };
        let Some(ask) = project.poll_preview(now) else {
            return;
        };
        let backend = Arc::clone(project.backend());
        let ticket = self.slots.start(Slot::Preview);
        fx.spawn(
            ticket,
            Job::Request {
                backend,
                actor: Arc::clone(&self.actor),
                request: Box::new(ask.request()),
            },
        );
    }

    fn opened(&mut self, bound: Bound, fx: &mut Effects) {
        let Bound { resolved, entry } = bound;
        let step = entry.step;
        let attached = resolved.hold.runs();
        self.table_embed = match entry.finished {
            Some(_) => TableEmbed::Declined,
            None => TableEmbed::Allowed,
        };
        self.screen = Screen::Project(Project::new(resolved, entry));
        self.attach_failures = 0;
        if attached {
            self.subscribe(None, fx);
        }
        self.dispatch(
            Pending {
                request: Request::Step { step },
                then: None,
            },
            fx,
        );
    }

    fn failed(&mut self, error: &ApiError, now: Instant) {
        let out = error.msg.render(LOCALE, &error.args);
        if let Screen::Start(start) = &mut self.screen {
            start.open_failed(&out);
        }
        self.flash.set(Level::Error, out, now);
    }

    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        frame.render_widget(Block::new().style(self.theme.base()), area);
        let [top, body, bottom] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(area);
        self.title.clear();
        match &mut self.screen {
            Screen::Start(start) => {
                let path = match start.place() {
                    Place::Root(path) | Place::Fixed(path) => path,
                };
                self.title.push_str(&path.to_string_lossy());
                header(
                    frame,
                    top,
                    &self.theme,
                    "Projects",
                    Detail::Path(&self.title),
                    None,
                );
            }
            Screen::Project(project) => {
                let waiting = self
                    .prompts
                    .iter()
                    .filter(|view| self.hidden.contains(&view.id))
                    .count();
                if waiting > 0 {
                    let noun = if waiting == 1 { "request" } else { "requests" };
                    let _ = write!(self.title, "{waiting} {noun}{WAITING}");
                }
                self.title.push_str(scope_label(project.entry().scope));
                let (name, status) = project.heading();
                header(
                    frame,
                    top,
                    &self.theme,
                    &name,
                    Detail::Note(&self.title),
                    status,
                );
            }
        }
        let picks = match &self.dialog {
            Some(Dialog::Choice(choice)) => Picks {
                finish: choice.finish_steps(),
                depth: choice.depth(),
            },
            Some(Dialog::Confirm(confirm)) => Picks {
                finish: confirm.finish_steps(),
                depth: confirm.depth(),
            },
            _ => Picks::default(),
        };
        match &mut self.screen {
            Screen::Start(start) => start.render(frame, body, &self.theme, self.tick),
            Screen::Project(project) => {
                let depth = picks.depth.or(project.depth());
                let finished = project.finished();
                if let Some(ops) = project.step_mut().and_then(Step::ops_mut) {
                    ops.show_picks(Picks { depth, ..picks });
                    ops.show_finished(finished);
                }
                project.render(frame, body, &self.theme, self.tick);
            }
        }
        let context = self.context();
        let under = self.under();
        let idle = match (&self.dialog, &self.screen) {
            (None, Screen::Project(project)) => {
                project.step().map_or_else(Idle::default, Step::idle)
            }
            _ => Idle::default(),
        };
        context.footer(frame, bottom, &self.theme, under, idle, self.flash.get());
        match &mut self.dialog {
            Some(Dialog::Unlock(unlock)) => unlock.render(frame, &self.theme, self.tick),
            Some(Dialog::Quit(quit)) => quit.render(frame, &self.theme),
            Some(Dialog::Confirm(confirm)) => confirm.render(frame, &self.theme),
            Some(Dialog::Bulk(bulk)) => bulk.render(frame, &self.theme),
            Some(Dialog::Choice(choice)) => choice.render(frame, &self.theme),
            Some(Dialog::Prompt(prompt)) => prompt.render(frame, &self.theme),
            Some(Dialog::Downloads(downloads)) => downloads.render(frame, &self.theme),
            None => {}
        }
        if self.help {
            context.help_overlay(frame, &self.theme, under, &mut self.help_scroll);
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/tui/src/app/tests.rs"]
mod tests;
