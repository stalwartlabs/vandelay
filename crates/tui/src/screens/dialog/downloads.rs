/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::iter;
use std::mem;
use std::path::MAIN_SEPARATOR;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Margin;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthChar;
use vandelay_migrate::flow::api::{FileRef, Request, Secret};
use vandelay_migrate::flow::id::DownloadKind;
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::view::DownloadTarget;
use vandelay_migrate::secrets::password::EXPORT_PASSPHRASE_MIN_CHARS;

use crate::keymap::{Context, code, key, keys, resolve};
use crate::text::LOCALE;
use crate::theme::{Level, Theme};
use crate::widgets::chrome::{centered, clear_popup, wrap_lines};
use crate::widgets::input::Input;

use super::WIDTH;

const CHROME_ROWS: u16 = 4;
const GUTTER: u16 = 4;
const PICKED: &str = "› ";
const UNPICKED: &str = "  ";
const WRITTEN: &str = "Written to";
const BASE_DN_EMPTY: &str = "enter the base DN, for example dc=example,dc=org";
const TOO_SHORT: &str = "the passphrase is too short; nothing was created";
const PICK_KEYS: &str = "up and down choose    enter fetch    esc close";
const BASE_DN_KEYS: &str = "enter fetch    esc close";
const PASSPHRASE_KEYS: &str = "enter next field, then fetch    tab switch    esc close";
const WRITTEN_KEYS_TEXT: &str = "enter or esc close";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadAction {
    Up,
    Down,
    Fetch,
    Close,
}

keys! { pub DOWNLOAD_KEYS, pub DOWNLOAD_HINTS: DownloadAction;
    "up k" Up "previous" "previous" [code(KeyCode::Up), key('k')],
    "down j" Down "next" "next" [code(KeyCode::Down), key('j')],
    "enter" Fetch "fetch the download" "fetch" [code(KeyCode::Enter)],
    "esc" Close "close" "close" [code(KeyCode::Esc)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldAction {
    Submit,
    Switch,
    Close,
}

keys! { pub FIELD_KEYS, pub FIELD_HINTS: FieldAction;
    "enter" Submit "fetch (a passphrase moves to its repeat first)" "fetch" [code(KeyCode::Enter)],
    "tab" Switch "other passphrase field" - [code(KeyCode::Tab), code(KeyCode::BackTab)],
    "esc" Close "close and discard what was typed" "close" [code(KeyCode::Esc)],
}

keys! { pub WRITTEN_KEYS, pub WRITTEN_HINTS: DownloadAction;
    "enter esc" Close "close" "close" [code(KeyCode::Enter), code(KeyCode::Esc)],
}

pub enum Fetch {
    Send(Request),
    Close,
    Consumed,
    Ignored,
}

enum Stage {
    Pick,
    BaseDn(Input),
    Passphrase {
        passphrase: Input,
        repeat: Input,
        on_repeat: bool,
    },
    Written(FileRef),
}

pub struct Downloads {
    items: Box<[DownloadTarget]>,
    at: usize,
    stage: Stage,
    error: Option<&'static str>,
}

impl Downloads {
    pub fn new(items: Box<[DownloadTarget]>) -> Option<Downloads> {
        (!items.is_empty()).then_some(Downloads {
            items,
            at: 0,
            stage: Stage::Pick,
            error: None,
        })
    }

    pub fn written(file: FileRef) -> Downloads {
        Downloads {
            items: Box::default(),
            at: 0,
            stage: Stage::Written(file),
            error: None,
        }
    }

    pub fn context(&self) -> Context {
        match self.stage {
            Stage::Pick => Context::Downloads,
            Stage::BaseDn(_) | Stage::Passphrase { .. } => Context::DownloadField,
            Stage::Written(_) => Context::Downloaded,
        }
    }

    pub fn handle(&mut self, event: KeyEvent) -> Fetch {
        match self.stage {
            Stage::Pick => self.pick(event),
            Stage::BaseDn(_) | Stage::Passphrase { .. } => self.field(event),
            Stage::Written(_) => match resolve(WRITTEN_KEYS, event) {
                Some(_) => Fetch::Close,
                None => Fetch::Ignored,
            },
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(input) = self.active() {
            input.paste(text);
        }
    }

    fn pick(&mut self, event: KeyEvent) -> Fetch {
        let Some(action) = resolve(DOWNLOAD_KEYS, event) else {
            return Fetch::Ignored;
        };
        match action {
            DownloadAction::Up => self.at = self.at.saturating_sub(1),
            DownloadAction::Down => {
                self.at = self
                    .at
                    .saturating_add(1)
                    .min(self.items.len().saturating_sub(1));
            }
            DownloadAction::Close => return Fetch::Close,
            DownloadAction::Fetch => {
                let Some(&target) = self.items.get(self.at) else {
                    return Fetch::Consumed;
                };
                match target {
                    DownloadTarget::Report(format) => {
                        return Fetch::Send(Request::Report { format });
                    }
                    DownloadTarget::File(DownloadKind::UsersLdif) => {
                        self.stage = Stage::BaseDn(Input::default());
                    }
                    DownloadTarget::File(DownloadKind::TemporaryPasswords) => {
                        self.stage = Stage::Passphrase {
                            passphrase: Input::masked(""),
                            repeat: Input::masked(""),
                            on_repeat: false,
                        };
                    }
                    DownloadTarget::File(kind) => return Fetch::Send(download(kind, None, None)),
                }
            }
        }
        Fetch::Consumed
    }

    fn field(&mut self, event: KeyEvent) -> Fetch {
        match resolve(FIELD_KEYS, event) {
            Some(FieldAction::Close) => Fetch::Close,
            Some(FieldAction::Switch) => {
                if let Stage::Passphrase { on_repeat, .. } = &mut self.stage {
                    *on_repeat = !*on_repeat;
                }
                Fetch::Consumed
            }
            Some(FieldAction::Submit) => self.submit(),
            None => {
                if let Some(input) = self.active() {
                    input.handle(event);
                }
                Fetch::Consumed
            }
        }
    }

    fn active(&mut self) -> Option<&mut Input> {
        match &mut self.stage {
            Stage::BaseDn(input) => Some(input),
            Stage::Passphrase {
                passphrase,
                repeat,
                on_repeat,
            } => Some(if *on_repeat { repeat } else { passphrase }),
            Stage::Pick | Stage::Written(_) => None,
        }
    }

    fn submit(&mut self) -> Fetch {
        let Downloads { stage, error, .. } = self;
        *error = None;
        match stage {
            Stage::BaseDn(input) => {
                let base_dn = input.value().trim();
                if base_dn.is_empty() {
                    *error = Some(BASE_DN_EMPTY);
                    return Fetch::Consumed;
                }
                Fetch::Send(download(
                    DownloadKind::UsersLdif,
                    Some(base_dn.into()),
                    None,
                ))
            }
            Stage::Passphrase {
                passphrase,
                repeat,
                on_repeat,
            } => {
                if passphrase.is_empty() {
                    repeat.clear();
                    *on_repeat = false;
                    *error = Some(TOO_SHORT);
                    return Fetch::Consumed;
                }
                if !*on_repeat {
                    *on_repeat = true;
                    return Fetch::Consumed;
                }
                let refused = if repeat.value() != passphrase.value() {
                    Some(Msg::UiPassphraseMismatch.text(LOCALE))
                } else if passphrase.value().chars().count() < EXPORT_PASSPHRASE_MIN_CHARS {
                    Some(TOO_SHORT)
                } else {
                    None
                };
                repeat.clear();
                if refused.is_some() {
                    passphrase.clear();
                    *on_repeat = false;
                    *error = refused;
                    return Fetch::Consumed;
                }
                let secret = Secret::new(mem::take(&mut *passphrase.take_secret()));
                Fetch::Send(download(
                    DownloadKind::TemporaryPasswords,
                    None,
                    Some(secret),
                ))
            }
            Stage::Pick | Stage::Written(_) => Fetch::Consumed,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, theme: &Theme) {
        let width = WIDTH.min(frame.area().width).saturating_sub(GUTTER).max(1);
        let room = usize::from(width);
        let error_style = theme.text().fg(theme.level(Level::Error));
        let accent = match &self.stage {
            Stage::Written(file) if !file.warnings.is_empty() => theme.level(Level::Warn),
            _ => theme.accent,
        };
        let mut buf = String::new();
        let mut lines = Vec::new();
        let keys = match &mut self.stage {
            Stage::Pick => {
                for (index, target) in self.items.iter().enumerate() {
                    let at = index == self.at;
                    let style = if at { theme.selected } else { theme.text() };
                    lines.push(Line::from(vec![
                        Span::styled(if at { PICKED } else { UNPICKED }, style),
                        Span::styled(label(*target).text(LOCALE), style),
                    ]));
                }
                PICK_KEYS
            }
            Stage::BaseDn(input) => {
                lines.push(Line::styled(Msg::UiBaseDn.text(LOCALE), theme.title()));
                lines.push(input.line(theme, width, true));
                BASE_DN_KEYS
            }
            Stage::Passphrase {
                passphrase,
                repeat,
                on_repeat,
            } => {
                Msg::UiExportPassphraseHelp.append(
                    LOCALE,
                    &[Arg::Count(EXPORT_PASSPHRASE_MIN_CHARS as u64)],
                    &mut buf,
                );
                lines.extend(wrap_lines(&buf, room).map(|row| Line::styled(row, theme.muted())));
                lines.push(Line::default());
                lines.push(Line::styled(Msg::UiPassphrase.text(LOCALE), theme.title()));
                lines.push(passphrase.line(theme, width, !*on_repeat));
                lines.push(Line::styled(
                    Msg::UiPassphraseRepeat.text(LOCALE),
                    theme.title(),
                ));
                lines.push(repeat.line(theme, width, *on_repeat));
                PASSPHRASE_KEYS
            }
            Stage::Written(file) => {
                let warn = theme.text().fg(theme.level(Level::Warn));
                for warning in &file.warnings {
                    lines.extend(wrap_lines(warning, room).map(|row| Line::styled(row, warn)));
                }
                if !file.warnings.is_empty() {
                    lines.push(Line::default());
                }
                lines.push(Line::styled(WRITTEN, theme.text()));
                buf.push_str(&file.path.to_string_lossy());
                lines.extend(wrap_path(&buf, room).map(|row| Line::styled(row, theme.strong())));
                WRITTEN_KEYS_TEXT
            }
        };
        lines.push(Line::default());
        match self.error {
            Some(error) => {
                lines.extend(wrap_lines(error, room).map(|row| Line::styled(row, error_style)))
            }
            None => lines.push(Line::styled(keys, theme.muted())),
        }
        let height = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .saturating_add(CHROME_ROWS);
        let popup = centered(frame.area(), WIDTH, height);
        clear_popup(frame, popup, theme);
        let mut title = String::from(" ");
        title.push_str(Msg::UiDownloads.text(LOCALE));
        title.push(' ');
        let block = theme.popup_block(title, accent);
        let inner = block.inner(popup).inner(Margin::new(1, 1));
        frame.render_widget(block, popup);
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

fn wrap_path(path: &str, room: usize) -> impl Iterator<Item = &str> {
    let mut rest = path;
    iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut used = 0;
        let mut after_slash = None;
        let mut end = rest.len();
        for (index, c) in rest.char_indices() {
            used += c.width().unwrap_or(0);
            if used > room {
                end = after_slash.unwrap_or(index.max(c.len_utf8()));
                break;
            }
            if c == MAIN_SEPARATOR || c == '/' {
                after_slash = Some(index + c.len_utf8());
            }
        }
        let (head, tail) = rest.split_at_checked(end).unwrap_or((rest, ""));
        rest = tail;
        Some(head)
    })
}

const fn label(target: DownloadTarget) -> Msg {
    match target {
        DownloadTarget::File(kind) => kind.label(),
        DownloadTarget::Report(format) => format.label(),
    }
}

fn download(kind: DownloadKind, base_dn: Option<Box<str>>, passphrase: Option<Secret>) -> Request {
    Request::Download {
        kind,
        base_dn,
        temp_passwords: false,
        passphrase,
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/dialog/downloads/tests.rs"]
mod tests;
