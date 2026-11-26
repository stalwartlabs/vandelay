/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::iter;
use std::sync::Arc;
use std::time::Instant;

use ratatui::Frame;
use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use vandelay_migrate::control::{Control, LocalControl};
use vandelay_migrate::flow::api::{AccountRef, LogLine, ProjectEntry, Request};
use vandelay_migrate::flow::backend::Backend;
use vandelay_migrate::flow::event::ApiEvent;
use vandelay_migrate::flow::id::{StepId, TableId};
use vandelay_migrate::flow::table::Page;
use vandelay_migrate::flow::view::{Nav, StepView};
use vandelay_migrate::jobs::{AccountId, VerifyDepth};
use vandelay_migrate::runner::{Runner, RunnerState};

use crate::form::Carry;
use crate::hold::{Hold, Resolved};
use crate::keymap::{Context, Hint};
use crate::screens::ops::log::Feed;
use crate::screens::ops::preview::{Ask, Failure};
use crate::screens::ops::{Layout as OpsLayout, Ops};
use crate::screens::start::scope_label;
use crate::screens::step::{Handled, Step, Then};
use crate::stream::{Stream, Subscribe};
use crate::text::LOCALE;
use crate::theme::{Level, Theme};
use crate::widgets::chrome::Status;
use crate::widgets::spinner;

pub const HINTS: &[Hint] = &[Hint {
    label: "esc",
    desc: "back to the projects",
    footer: Some("projects"),
}];

const FAILED: &str = "could not read the step";
const OPENING: &str = " opening";
const DRAINING: &str = "q again exits at once; draining";
const SEPARATOR: &str = " · ";
const RAIL_SEP: &str = "›";
const COMPACT_TAB: &str = "•";
const TAB_KEYS: [&str; 5] = [" 1", "  2", "  3", "  4", "  5"];
const _: () = assert!(StepId::OPS.len() == TAB_KEYS.len());

enum Shown {
    Loading,
    View(Box<Step>),
    Failed,
}

pub enum Shows {
    Opened,
    Rejected,
    Hidden(Then),
    Saved(Then),
}

pub struct Project {
    hold: Hold,
    backend: Arc<Backend>,
    runner: Option<Box<Runner>>,
    stream: Option<Stream>,
    subscribed: bool,
    seq: Option<u64>,
    state: Option<RunnerState>,
    draining: bool,
    entry: ProjectEntry,
    shown: Shown,
    then: Option<Then>,
    busy: bool,
    banner: String,
    feed: Feed,
    depth: Option<VerifyDepth>,
    finished: bool,
}

impl Project {
    pub fn new(resolved: Resolved, entry: ProjectEntry) -> Project {
        Project {
            hold: resolved.hold,
            backend: Arc::new(resolved.backend),
            runner: None,
            stream: None,
            subscribed: false,
            seq: None,
            state: None,
            draining: false,
            finished: entry.finished.is_some(),
            entry,
            shown: Shown::Loading,
            then: None,
            busy: true,
            banner: String::new(),
            feed: Feed::default(),
            depth: None,
        }
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    pub fn mark_finished(&mut self) {
        self.finished = true;
    }

    pub fn depth(&self) -> Option<VerifyDepth> {
        self.depth
    }

    pub fn chose_depth(&mut self, depth: VerifyDepth) {
        self.depth = Some(depth);
    }

    pub fn backend(&self) -> &Arc<Backend> {
        &self.backend
    }

    pub fn hold(&self) -> Hold {
        self.hold
    }

    pub fn link(&mut self, resolved: Resolved) {
        self.stream = None;
        self.state = None;
        self.hold = resolved.hold;
        self.backend = Arc::new(resolved.backend);
        self.sync_detection();
    }

    pub fn embed(&mut self, runner: Box<Runner>) -> u64 {
        self.stream = None;
        self.state = None;
        self.hold = Hold::Embedded;
        self.sync_detection();
        self.seq = None;
        self.backend = Arc::new(Backend::Control(runner.control()));
        let first = runner.first_seq();
        self.runner = Some(runner);
        first
    }

    pub fn has_runner(&self) -> bool {
        self.runner.is_some()
    }

    pub fn local(&self) -> Option<LocalControl> {
        match self.runner.as_deref().map(Runner::control) {
            Some(Control::Local(local)) => Some(local),
            Some(Control::Remote(_)) | None => None,
        }
    }

    pub fn take_runner(&mut self) -> Option<Box<Runner>> {
        self.runner.take()
    }

    pub fn subscribe(&mut self, after: Option<u64>, generation: u32) -> Option<Box<Subscribe>> {
        let Backend::Control(control) = &*self.backend else {
            return None;
        };
        let after = self.seq.or(after);
        let (stream, subscribe) = Stream::new(control.clone(), after, generation);
        self.stream = Some(stream);
        self.subscribed = false;
        Some(Box::new(subscribe))
    }

    pub fn has_stream(&self) -> bool {
        self.stream.is_some()
    }

    pub fn streams(&self, generation: u32) -> bool {
        self.stream
            .as_ref()
            .is_some_and(|stream| stream.generation() == generation)
    }

    pub fn seq(&self) -> Option<u64> {
        self.seq
    }

    pub fn subscribed(&mut self, seq: u64) {
        self.subscribed = true;
        self.seq.get_or_insert(seq);
    }

    pub fn applied(&mut self, seq: u64) {
        self.seq = Some(seq);
    }

    pub fn ended(&mut self) -> bool {
        self.stream = None;
        self.subscribed
    }

    pub fn set_state(&mut self, state: RunnerState) {
        self.state = Some(state);
    }

    pub fn set_draining(&mut self, draining: bool) {
        self.draining = draining;
    }

    pub fn entry(&self) -> &ProjectEntry {
        &self.entry
    }

    pub fn step(&self) -> Option<&Step> {
        match &self.shown {
            Shown::View(step) => Some(step),
            Shown::Loading | Shown::Failed => None,
        }
    }

    pub fn step_mut(&mut self) -> Option<&mut Step> {
        match &mut self.shown {
            Shown::View(step) => Some(step),
            Shown::Loading | Shown::Failed => None,
        }
    }

    pub fn page(&mut self, page: Page) {
        if let Some(table) = self.step_mut().and_then(|step| step.table_mut(page.table)) {
            table.arrive(page);
        }
    }

    pub fn counted(&mut self, id: TableId, total: Option<u64>) -> Option<u64> {
        self.step_mut()
            .and_then(|step| step.table_mut(id))
            .and_then(|table| table.counted(total))
    }

    pub fn table_failed(&mut self, id: TableId, failure: impl Into<Box<str>>) {
        if let Some(table) = self.step_mut().and_then(|step| step.table_mut(id)) {
            table.fail(failure);
        }
    }

    pub fn view(&self) -> Option<&StepView> {
        self.step().map(Step::view)
    }

    pub fn is_loading(&self) -> bool {
        self.busy
    }

    pub fn context(&self) -> Context {
        self.step().map_or(Context::Project, Step::context)
    }

    pub fn handle(&mut self, event: KeyEvent) -> Handled {
        match &mut self.shown {
            Shown::View(step) => step.handle(event),
            Shown::Loading | Shown::Failed => Handled::Ignored,
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Shown::View(step) = &mut self.shown {
            step.paste(text);
        }
    }

    pub fn request(&mut self, then: Option<Then>) {
        self.then = then;
        self.busy = true;
    }

    pub fn show(&mut self, view: Box<StepView>) -> Shows {
        self.busy = false;
        let mut next = Step::new(view);
        next.set_detection(self.hold.detection());
        let same = match &self.shown {
            Shown::View(old) if old.view().step == next.view().step => Some(old),
            _ => None,
        };
        let shows = match self.then.take() {
            None => Shows::Opened,
            Some(then)
                if next.has_errors() && same.is_some_and(|old| old.refused_only_hidden(&next)) =>
            {
                Shows::Hidden(then)
            }
            Some(_) if next.has_errors() => Shows::Rejected,
            Some(then) => Shows::Saved(then),
        };
        if let Shown::View(old) = &mut self.shown
            && old.view().step == next.view().step
        {
            let carry = match shows {
                Shows::Opened => Carry::Refreshed,
                Shows::Rejected | Shows::Hidden(_) => Carry::Rejected,
                Shows::Saved(_) => Carry::Saved,
            };
            next.inherit(old, carry);
        }
        self.replace(next);
        shows
    }

    pub fn refreshed(&mut self, view: Box<StepView>) {
        let Shown::View(old) = &mut self.shown else {
            return;
        };
        if old.view().step != view.step {
            return;
        }
        let mut next = Step::new(view);
        next.set_detection(self.hold.detection());
        next.inherit(old, Carry::Refreshed);
        self.replace(next);
    }

    fn replace(&mut self, mut next: Step) {
        if let Shown::View(old) = &mut self.shown
            && let Some(ops) = old.ops_mut()
        {
            ops.park_feed(&mut self.feed);
        }
        if let Some(ops) = next.ops_mut() {
            ops.adopt_feed(&mut self.feed);
        }
        self.shown = Shown::View(Box::new(next));
    }

    fn sync_detection(&mut self) {
        if let Shown::View(step) = &mut self.shown {
            step.set_detection(self.hold.detection());
        }
    }

    pub fn failed(&mut self) {
        self.busy = false;
        self.then = None;
        if matches!(self.shown, Shown::Loading) {
            self.shown = Shown::Failed;
        }
    }

    fn ops_mut(&mut self) -> Option<&mut Ops> {
        match &mut self.shown {
            Shown::View(step) => step.ops_mut(),
            Shown::Loading | Shown::Failed => None,
        }
    }

    pub fn account(&self) -> Option<AccountId> {
        self.step()?.ops()?.account()
    }

    pub fn refresh_request(&self) -> Option<Request> {
        let view = self.view()?;
        Some(match (view.step, self.account()) {
            (StepId::AccountDetail, Some(id)) => Request::Account {
                id: AccountRef::Id(id),
            },
            (step, _) => Request::Step { step },
        })
    }

    pub fn idle(&mut self) {
        self.busy = false;
        self.then = None;
    }

    pub fn log_failed(&mut self, error: Box<str>, now: Instant) -> Option<&str> {
        self.ops_mut()?.log_failed(error, now)
    }

    pub fn poll_log(&mut self, now: Instant) -> Option<(AccountId, u64)> {
        self.ops_mut()?.poll(now)
    }

    pub fn poll_preview(&mut self, now: Instant) -> Option<Ask> {
        self.ops_mut()?.poll_preview(now)
    }

    pub fn previewed(&mut self, text: Box<str>) {
        if let Some(ops) = self.ops_mut() {
            ops.previewed(text);
        }
    }

    pub fn preview_failed(&mut self, failure: Failure, now: Instant) {
        if let Some(ops) = self.ops_mut() {
            ops.preview_failed(failure, now);
        }
    }

    pub fn log_deadline(&self) -> Option<Instant> {
        self.step()?.ops()?.deadline()
    }

    pub fn logged(&mut self, lines: Vec<LogLine>, next: u64, now: Instant) {
        if let Some(ops) = self.ops_mut() {
            ops.logged(lines, next, now);
        }
    }

    pub fn stream(&mut self, event: &ApiEvent) -> bool {
        match self.ops_mut() {
            Some(ops) if ops.layout() == OpsLayout::Dashboard => ops.stream(event),
            _ => {
                self.feed.push(event);
                false
            }
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, tick: u64) {
        let area = self.render_tabs(frame, area, theme);
        let busy = self.busy.then_some(tick);
        if let Shown::View(step) = &mut self.shown {
            step.render(frame, area, theme, busy);
            return;
        }
        let block = theme.panel(" Project ", true);
        let inner = block.inner(area).inner(Margin::new(1, 0));
        frame.render_widget(block, area);
        let title = theme.title();
        let row = |label: &'static str, value| Line::from(vec![Span::styled(label, title), value]);
        let mut next = row("Next step  ", Span::raw(""));
        match &self.shown {
            Shown::Failed => next.push_span(Span::styled(FAILED, theme.text())),
            Shown::Loading | Shown::View(_) => {
                next.push_span(Span::styled(spinner::frame(tick), theme.text()));
                next.push_span(Span::styled(OPENING, theme.text()));
            }
        }
        let lines = vec![
            row(
                "Directory  ",
                Span::styled(self.entry.dir.to_string_lossy(), theme.text()),
            ),
            row("Project id ", Span::styled(&*self.entry.id, theme.text())),
            row(
                "Scope      ",
                Span::styled(scope_label(self.entry.scope), theme.text()),
            ),
            next,
        ];
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

impl Project {
    pub fn heading(&mut self) -> (Cow<'_, str>, Option<Status<'_>>) {
        self.banner.clear();
        if self.draining {
            self.banner.push_str(DRAINING);
        } else if self.hold.write_banner(&mut self.banner)
            && let Some(state) = self.state
        {
            self.banner.push_str(SEPARATOR);
            self.banner.push_str(state.label().text(LOCALE));
        }
        let level = match (self.draining, self.hold, self.state) {
            (true, ..) | (_, Hold::Held, _) | (_, _, Some(RunnerState::PlanChanged)) => Level::Warn,
            _ => Level::Info,
        };
        let name = self.entry.dir.file_name().map_or_else(
            || self.entry.dir.to_string_lossy(),
            |name| name.to_string_lossy(),
        );
        let status = (!self.banner.is_empty()).then_some(Status {
            level,
            text: &self.banner,
        });
        (name, status)
    }

    fn render_tabs(&self, frame: &mut Frame, area: Rect, theme: &Theme) -> Rect {
        let Some(current) = self.view().map(|view| view.step) else {
            return area;
        };
        let [top, rest] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
        let room = usize::from(top.width);
        let line = [Fit::Full, Fit::Tight]
            .into_iter()
            .map(|fit| self.tab_line(current, theme, fit))
            .find(|line| line.width() <= room)
            .unwrap_or_else(|| self.tab_line(current, theme, Fit::Compact));
        frame.render_widget(Paragraph::new(line), top);
        rest
    }

    fn tab_line(&self, current: StepId, theme: &Theme, fit: Fit) -> Line<'static> {
        let label = |step: StepId, on: bool| match fit {
            Fit::Compact if !on => COMPACT_TAB,
            Fit::Full | Fit::Tight | Fit::Compact => Rail::label(step),
        };
        let mut line = Line::from(Span::raw(" "));
        match Rail::of(current) {
            Rail::Ops(on) => {
                for (step, key) in StepId::OPS.into_iter().zip(TAB_KEYS) {
                    line.push_span(Span::styled(key, theme.key));
                    match (step == on, fit) {
                        (true, _) => push_tab(&mut line, Rail::label(step), theme.selected),
                        (false, Fit::Full | Fit::Tight) => {
                            push_tab(&mut line, Rail::label(step), theme.muted());
                        }
                        (false, Fit::Compact) => {}
                    }
                }
            }
            Rail::Wizard => {
                let scope = self.entry.scope;
                let steps =
                    iter::successors(Some(StepId::Start), |step| Nav::of(*step, scope).next)
                        .filter(|step| *step != StepId::Start);
                let mut past = steps.clone().any(|step| step == current);
                for (index, step) in steps.enumerate() {
                    if index > 0 && fit == Fit::Full {
                        line.push_span(Span::styled(RAIL_SEP, theme.muted()));
                    }
                    let on = step == current;
                    let style = if on {
                        past = false;
                        theme.selected
                    } else if past {
                        theme.text()
                    } else {
                        theme.muted()
                    };
                    push_tab(&mut line, label(step, on), style);
                }
            }
        }
        line
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fit {
    Full,
    Tight,
    Compact,
}

fn push_tab(line: &mut Line<'static>, label: &'static str, style: Style) {
    line.push_span(Span::styled(" ", style));
    line.push_span(Span::styled(label, style));
    line.push_span(Span::styled(" ", style));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rail {
    Wizard,
    Ops(StepId),
}

impl Rail {
    fn of(step: StepId) -> Rail {
        match step {
            StepId::AccountDetail => Rail::Ops(StepId::Dashboard),
            step if StepId::OPS.contains(&step) => Rail::Ops(step),
            _ => Rail::Wizard,
        }
    }

    fn label(step: StepId) -> &'static str {
        match step {
            StepId::Start => "Start",
            StepId::Target => "Target",
            StepId::SourceDetect => "Source",
            StepId::SourceAccess => "Access",
            StepId::Accounts | StepId::Account => "Accounts",
            StepId::Data => "Data",
            StepId::Provisioning => "Provisioning",
            StepId::Cutover => "Cutover",
            StepId::Preflight => "Pre-flight",
            StepId::Dashboard | StepId::AccountDetail => "Dashboard",
            StepId::CutoverProxy => "Proxy cutover",
            StepId::CutoverDomain => "Domain cutover",
            StepId::Verify => "Verify",
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/screens/project/tests.rs"]
mod tests;
