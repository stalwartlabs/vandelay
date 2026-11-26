/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;
use vandelay_engine::logging::Logo;
use vandelay_migrate::flow::api::ProjectEntry;
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::plan::Scope;

use crate::keymap::{Context, code, is_text, key, keys, resolve};
use crate::screens::dialog::choice::{PICKED, UNPICKED};
use crate::text::LOCALE;
use crate::theme::{Level, Theme};
use crate::widgets::chrome::{centered, clear_popup};
use crate::widgets::input::Input;
use crate::widgets::spinner;

const FORM_WIDTH: u16 = 72;
const FORM_HEIGHT: u16 = 9;
const LABEL_WIDTH: u16 = 19;
const SELECTED: &str = "▸ ";
const UNSELECTED: &str = "  ";
const EMPTY_ROOT: &str = "No projects here yet: press n to create one.";
const BANNER_GAP: u16 = 1;
const BANNER_MARGIN: u16 = 2;
const MIN_LIST_HEIGHT: u16 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartAction {
    Up,
    Down,
    Open,
    New,
    Reload,
}

keys! { pub KEYS, pub HINTS: StartAction;
    "↑ k" Up "previous project" - [code(KeyCode::Up), key('k')],
    "↓ j" Down "next project" - [code(KeyCode::Down), key('j')],
    "⏎" Open "open the project" "open" [code(KeyCode::Enter)],
    "n" New "new project" "new" [key('n')],
    "r" Reload "reload the list" "reload" [key('r')],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewAction {
    Create,
    Scope,
    Cancel,
}

keys! { pub NEW_KEYS, pub NEW_HINTS: NewAction;
    "⏎" Create "create the project" "create" [code(KeyCode::Enter)],
    "tab" Scope "scope: whole server / one account" "scope" [code(KeyCode::Tab), code(KeyCode::BackTab)],
    "esc" Cancel "cancel" "cancel" [code(KeyCode::Esc)],
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    None,
    Open(PathBuf),
    Create(PathBuf, Scope),
    Reload,
    Cancel,
}

pub enum Place {
    Root(PathBuf),
    Fixed(PathBuf),
}

pub struct NewProject {
    name: Input,
    scope: Scope,
}

pub struct Start {
    place: Place,
    entries: Vec<ProjectEntry>,
    errors: Vec<Option<Box<str>>>,
    selected: usize,
    loading: bool,
    new: Option<NewProject>,
    failure: Option<Box<str>>,
    line: String,
}

impl Start {
    pub fn new(place: Place) -> Start {
        let new = matches!(place, Place::Fixed(_)).then(|| NewProject {
            name: Input::default(),
            scope: Scope::Server,
        });
        Start {
            place,
            entries: Vec::new(),
            errors: Vec::new(),
            selected: 0,
            loading: false,
            new,
            failure: None,
            line: String::new(),
        }
    }

    pub fn place(&self) -> &Place {
        &self.place
    }

    pub fn context(&self) -> Context {
        if self.new.is_some() {
            Context::NewProject
        } else {
            Context::Start
        }
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    pub fn opening(&mut self) {
        if matches!(self.place, Place::Fixed(_)) {
            self.new = None;
            self.failure = None;
        }
    }

    pub fn open_failed(&mut self, error: &str) {
        if matches!(self.place, Place::Fixed(_)) && self.new.is_none() {
            self.failure = Some(error.into());
        }
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn listed(&mut self, entries: Vec<ProjectEntry>) {
        self.errors.clear();
        self.errors.extend(entries.iter().map(|entry| {
            entry.error.as_ref().map(|error| {
                let mut out = String::from("  ");
                error.msg.append(LOCALE, &error.args, &mut out);
                out.into_boxed_str()
            })
        }));
        self.entries = entries;
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
        self.loading = false;
    }

    pub fn entries(&self) -> &[ProjectEntry] {
        &self.entries
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn handle(&mut self, event: KeyEvent) -> Option<Command> {
        match &mut self.new {
            Some(new) => new.handle(&self.place, event),
            None => self.list_key(event),
        }
        .inspect(|command| {
            if matches!(command, Command::Cancel) {
                self.new = None;
            }
        })
    }

    pub fn paste(&mut self, text: &str) {
        if let (Some(new), Place::Root(_)) = (&mut self.new, &self.place) {
            new.name.paste(text);
        }
    }

    fn list_key(&mut self, event: KeyEvent) -> Option<Command> {
        let action = resolve(KEYS, event)?;
        Some(match action {
            StartAction::Up => {
                self.selected = self.selected.saturating_sub(1);
                Command::None
            }
            StartAction::Down => {
                if self.selected + 1 < self.entries.len() {
                    self.selected += 1;
                }
                Command::None
            }
            StartAction::Open => match self.entries.get(self.selected) {
                Some(entry) => Command::Open(entry.dir.clone()),
                None => Command::None,
            },
            StartAction::New => {
                self.new = Some(NewProject {
                    name: Input::default(),
                    scope: Scope::Server,
                });
                Command::None
            }
            StartAction::Reload => Command::Reload,
        })
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, tick: u64) {
        let list = match Banner::fitting(area) {
            Some(banner) => {
                let [top, list] =
                    Layout::vertical([Constraint::Length(banner.height()), Constraint::Fill(1)])
                        .areas(area);
                banner.render(frame, top, theme);
                list
            }
            None => area,
        };
        let block = theme.panel(" Projects ", self.new.is_none());
        let inner = block.inner(list).inner(Margin::new(1, 0));
        frame.render_widget(block, list);
        if self.loading {
            self.line.clear();
            self.line.push_str(spinner::frame(tick));
            self.line.push_str(" reading the projects");
            frame.render_widget(
                Paragraph::new(Line::styled(&*self.line, theme.muted())),
                inner,
            );
        } else if self.entries.is_empty() {
            let line = match (&self.place, &self.failure) {
                (Place::Root(_), _) => Line::styled(EMPTY_ROOT, theme.muted()),
                (Place::Fixed(_), Some(failure)) => {
                    Line::styled(&**failure, theme.text().fg(theme.level(Level::Error)))
                }
                (Place::Fixed(_), None) => Line::default(),
            };
            frame.render_widget(Paragraph::new(line), inner);
        } else {
            let rows = usize::from(inner.height);
            let skip = self.selected.saturating_sub(rows.saturating_sub(1));
            let lines: Vec<Line<'_>> = self
                .entries
                .iter()
                .zip(&self.errors)
                .enumerate()
                .skip(skip)
                .take(rows)
                .map(|(index, (entry, error))| {
                    entry_line(entry, error.as_deref(), index == self.selected, theme)
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), inner);
        }
        if let Some(new) = &mut self.new {
            new.render(frame, area, theme, &self.place);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Banner {
    Full(Logo),
    Mark,
}

impl Banner {
    pub fn fitting(area: Rect) -> Option<Banner> {
        [
            Banner::Full(Logo::Large),
            Banner::Full(Logo::Compact),
            Banner::Mark,
        ]
        .into_iter()
        .find(|banner| {
            area.width >= banner.columns().saturating_add(BANNER_MARGIN)
                && area.height >= banner.height().saturating_add(MIN_LIST_HEIGHT)
        })
    }

    pub fn height(self) -> u16 {
        self.logo().rows() + BANNER_GAP
    }

    fn logo(self) -> Logo {
        match self {
            Banner::Full(logo) => logo,
            Banner::Mark => Logo::Compact,
        }
    }

    fn columns(self) -> u16 {
        match self {
            Banner::Full(logo) => logo.columns(),
            Banner::Mark => Logo::Compact.mark_columns(),
        }
    }

    fn render(self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let mark = Style::new().fg(theme.brand);
        let lines: Text<'static> = self
            .logo()
            .parts()
            .map(|(left, right)| match self {
                Banner::Full(_) => Line::from(vec![
                    Span::styled(left, mark),
                    Span::styled(right, theme.title()),
                ]),
                Banner::Mark => Line::styled(left, mark),
            })
            .collect();
        let at = area.centered_horizontally(Constraint::Length(self.columns()));
        frame.render_widget(Paragraph::new(lines), at);
    }
}

impl NewProject {
    fn handle(&mut self, place: &Place, event: KeyEvent) -> Option<Command> {
        let root = match place {
            Place::Root(root) => Some(root),
            Place::Fixed(_) => None,
        };
        if root.is_some() && is_text(event) {
            self.name.handle(event);
            return Some(Command::None);
        }
        let action = resolve(NEW_KEYS, event)?;
        Some(match action {
            NewAction::Scope => {
                self.scope = match self.scope {
                    Scope::Server => Scope::Account,
                    Scope::Account => Scope::Server,
                };
                Command::None
            }
            NewAction::Cancel => Command::Cancel,
            NewAction::Create => match place {
                Place::Fixed(dir) => Command::Create(dir.clone(), self.scope),
                Place::Root(root) => {
                    let name = self.name.value().trim();
                    if name.is_empty() {
                        Command::None
                    } else {
                        Command::Create(root.join(name), self.scope)
                    }
                }
            },
        })
    }

    fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, place: &Place) {
        let popup = centered(area, FORM_WIDTH, FORM_HEIGHT);
        clear_popup(frame, popup, theme);
        let block = theme.popup_block(" New project ", theme.accent);
        let inner = block.inner(popup).inner(Margin::new(2, 1));
        frame.render_widget(block, popup);
        let [name_row, _, scope_row, _, help_row] =
            Layout::vertical([Constraint::Length(1); 5]).areas(inner);
        let [label, value] =
            Layout::horizontal([Constraint::Length(LABEL_WIDTH), Constraint::Fill(1)])
                .areas(name_row);
        frame.render_widget(
            Line::styled(Msg::UiProjectDir.text(LOCALE), theme.title()),
            label,
        );
        match place {
            Place::Root(_) => {
                frame.render_widget(self.name.line(theme, value.width, true), value);
            }
            Place::Fixed(dir) => {
                frame.render_widget(Line::styled(dir.to_string_lossy(), theme.text()), value);
            }
        }
        let [label, value] =
            Layout::horizontal([Constraint::Length(LABEL_WIDTH), Constraint::Fill(1)])
                .areas(scope_row);
        frame.render_widget(Line::styled("Scope", theme.title()), label);
        let choice = |scope: Scope| {
            let (mark, style) = if self.scope == scope {
                (PICKED, theme.selected)
            } else {
                (UNPICKED, theme.muted())
            };
            [
                Span::styled(mark, style),
                Span::styled(scope_label(scope), style),
            ]
        };
        let [server_mark, server] = choice(Scope::Server);
        let [account_mark, account] = choice(Scope::Account);
        frame.render_widget(
            Line::from(vec![
                server_mark,
                server,
                Span::raw("   "),
                account_mark,
                account,
            ]),
            value,
        );
        frame.render_widget(
            Line::styled(
                "The scope cannot change once the project exists.",
                theme.muted(),
            ),
            help_row,
        );
    }
}

fn entry_line<'a>(
    entry: &'a ProjectEntry,
    error: Option<&'a str>,
    selected: bool,
    theme: &Theme,
) -> Line<'a> {
    let name = entry.dir.file_name().map_or_else(
        || entry.dir.to_string_lossy(),
        |name| name.to_string_lossy(),
    );
    let style = if selected {
        theme.selected
    } else {
        theme.text()
    };
    let mut line = Line::from(vec![
        Span::styled(if selected { SELECTED } else { UNSELECTED }, style),
        Span::styled(name, style),
        Span::styled("  ", theme.muted()),
        Span::styled(scope_label(entry.scope), theme.muted()),
    ]);
    match entry.finished {
        Some(_) => line.push_span(Span::styled("  finished", theme.text())),
        None => {
            line.push_span(Span::styled("  next: ", theme.muted()));
            line.push_span(Span::styled(entry.step.name(), theme.text()));
        }
    }
    if let Some(error) = error {
        line.push_span(Span::styled(
            error,
            theme.text().fg(theme.level(Level::Error)),
        ));
    }
    line
}

pub fn scope_label(scope: Scope) -> &'static str {
    match scope {
        Scope::Server => "whole server",
        Scope::Account => "one account",
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/screens/start/tests.rs"]
mod tests;
