/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod bulk;
pub mod choice;
pub mod confirm;
pub mod downloads;
pub mod prompt;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Margin;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use vandelay_migrate::runner::Activity;
use vandelay_migrate::secrets::VaultFile;
use zeroize::Zeroizing;

use crate::keymap::{Key, code, ctrl, key, keys, matches, resolve, upper};
use crate::theme::{Level, Theme};
use crate::widgets::chrome::{centered, clear_popup};
use crate::widgets::input::Input;
use crate::widgets::spinner;

const WIDTH: u16 = 72;
const UNLOCK_HEIGHT: u16 = 9;
const QUIT_HEIGHT: u16 = 12;
pub(crate) const QUIT_KEY: &[Key] = &[ctrl('c')];
const UNLOCK_TITLE: &str = " Unlock the project ";
const UNLOCK_WHY: &str = "This needs the project's runner, which reads the secret store.";
const CREATE_WHY: &str =
    "This needs the project's runner. Choose a passphrase for its new secret store.";
const PASSPHRASE: &str = "Passphrase  ";
const REPEAT: &str = "Repeat      ";
const DIFFER: &str = "the passphrases differ";
const UNLOCKING: &str = " unlocking";
const QUIT_TITLE: &str = " Stop the runner ";
const QUIT_STOPS: &str = "The project's runner runs in this TUI and stops when you leave the project. Work stops at the next safe point and resumes on the next start (the TUI, `vandelay serve` or `vandelay migrate run`).";
const QUIT_SCHEDULED: &str = "Scheduled deltas and catch-ups do not run while no runner runs: `vandelay migrate run` under a terminal multiplexer, a container or a service keeps them going, and the TUI attaches to it.";
const QUIT_PROMPT: &str = "Y stop the work and leave    esc stay";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnlockAction {
    Submit,
    Switch,
    Cancel,
}

keys! { pub UNLOCK_KEYS, pub UNLOCK_HINTS: UnlockAction;
    "enter" Submit "unlock" "unlock" [code(KeyCode::Enter)],
    "tab" Switch "next field" - [code(KeyCode::Tab), code(KeyCode::BackTab)],
    "esc" Cancel "cancel" "cancel" [code(KeyCode::Esc)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitAction {
    Confirm,
    Cancel,
}

keys! { pub QUIT_KEYS, pub QUIT_HINTS: QuitAction;
    "Y" Confirm "stop the work and leave" "leave" [upper('Y')],
    "esc n" Cancel "stay" "stay" [code(KeyCode::Esc), key('n')],
}

pub enum Answer {
    Submit {
        passphrase: Zeroizing<String>,
        repeat: Option<Zeroizing<String>>,
    },
    Cancel,
    Consumed,
    Ignored,
}

pub struct Unlock {
    passphrase: Input,
    repeat: Option<Input>,
    on_repeat: bool,
    error: Option<Box<str>>,
    busy: bool,
}

impl Unlock {
    pub fn new(vault: VaultFile) -> Unlock {
        Unlock {
            passphrase: Input::masked(""),
            repeat: (vault == VaultFile::Missing).then(|| Input::masked("")),
            on_repeat: false,
            error: None,
            busy: false,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn handle(&mut self, event: KeyEvent) -> Answer {
        if matches(QUIT_KEY, event) {
            return Answer::Ignored;
        }
        if self.busy {
            return Answer::Consumed;
        }
        match resolve(UNLOCK_KEYS, event) {
            Some(UnlockAction::Submit) => self.submit(),
            Some(UnlockAction::Switch) => {
                self.on_repeat = self.repeat.is_some() && !self.on_repeat;
                Answer::Consumed
            }
            Some(UnlockAction::Cancel) => Answer::Cancel,
            None => {
                self.active().handle(event);
                Answer::Consumed
            }
        }
    }

    pub fn paste(&mut self, text: &str) {
        if !self.busy {
            self.active().paste(text);
        }
    }

    pub fn failed(&mut self, error: impl Into<Box<str>>) {
        self.busy = false;
        self.on_repeat = false;
        self.error = Some(error.into());
    }

    fn active(&mut self) -> &mut Input {
        match &mut self.repeat {
            Some(repeat) if self.on_repeat => repeat,
            _ => &mut self.passphrase,
        }
    }

    fn submit(&mut self) -> Answer {
        if self.passphrase.is_empty() {
            return Answer::Consumed;
        }
        let repeat = match &mut self.repeat {
            None => None,
            Some(_) if !self.on_repeat => {
                self.on_repeat = true;
                return Answer::Consumed;
            }
            Some(repeat) if repeat.value() != self.passphrase.value() => {
                repeat.clear();
                self.passphrase.clear();
                self.failed(DIFFER);
                return Answer::Consumed;
            }
            Some(repeat) => Some(repeat.take_secret()),
        };
        self.busy = true;
        self.error = None;
        Answer::Submit {
            passphrase: self.passphrase.take_secret(),
            repeat,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, theme: &Theme, tick: u64) {
        let popup = centered(frame.area(), WIDTH, UNLOCK_HEIGHT);
        clear_popup(frame, popup, theme);
        let block = theme.popup_block(UNLOCK_TITLE, theme.accent);
        let inner = block.inner(popup).inner(Margin::new(1, 0));
        frame.render_widget(block, popup);
        let width = inner
            .width
            .saturating_sub(u16::try_from(PASSPHRASE.len()).unwrap_or(0));
        let why = if self.repeat.is_some() {
            CREATE_WHY
        } else {
            UNLOCK_WHY
        };
        let mut lines = vec![Line::styled(why, theme.text()), Line::default()];
        let editing = !self.busy;
        let first = !self.on_repeat;
        lines.push(labelled(
            PASSPHRASE,
            self.passphrase.line(theme, width, editing && first),
            theme,
        ));
        if let Some(repeat) = &mut self.repeat {
            lines.push(labelled(
                REPEAT,
                repeat.line(theme, width, editing && !first),
                theme,
            ));
        }
        lines.push(Line::default());
        if self.busy {
            lines.push(Line::from(vec![
                Span::styled(spinner::frame(tick), theme.text()),
                Span::styled(UNLOCKING, theme.text()),
            ]));
        } else if let Some(error) = &self.error {
            lines.push(Line::styled(
                &**error,
                theme.text().fg(theme.level(Level::Error)),
            ));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

fn labelled<'a>(label: &'static str, mut line: Line<'a>, theme: &Theme) -> Line<'a> {
    line.spans.insert(0, Span::styled(label, theme.title()));
    line
}

pub struct Quit {
    activity: Activity,
}

impl Quit {
    pub fn new(activity: Activity) -> Quit {
        Quit { activity }
    }

    pub fn handle(&self, event: KeyEvent) -> Option<QuitAction> {
        resolve(QUIT_KEYS, event)
    }

    pub fn render(&self, frame: &mut Frame, theme: &Theme) {
        let popup = centered(frame.area(), WIDTH, QUIT_HEIGHT);
        clear_popup(frame, popup, theme);
        let accent = theme.level(Level::Warn);
        let block = theme.popup_block(QUIT_TITLE, accent);
        let inner = block.inner(popup).inner(Margin::new(1, 0));
        frame.render_widget(block, popup);
        let mut lines = vec![Line::styled(QUIT_STOPS, theme.text()), Line::default()];
        if self.activity.scheduled {
            lines.push(Line::styled(QUIT_SCHEDULED, theme.text()));
            lines.push(Line::default());
        }
        lines.push(Line::styled(QUIT_PROMPT, theme.strong()));
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/screens/dialog/tests.rs"]
mod tests;
