/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::iter::repeat_n;
use std::mem;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use zeroize::{Zeroize, Zeroizing};

use crate::theme::Theme;

const MASK: char = '•';
const CURSOR: &str = "█";
const BLANK: &str = " ";
const SECRET_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Echo {
    Plain,
    Masked,
}

#[derive(Clone, Debug)]
pub struct Input {
    value: String,
    cursor: usize,
    echo: Echo,
    shown: String,
}

impl Default for Input {
    fn default() -> Self {
        Input::new("")
    }
}

impl Input {
    pub fn new(value: &str) -> Self {
        Input {
            value: value.to_string(),
            cursor: value.len(),
            echo: Echo::Plain,
            shown: String::new(),
        }
    }

    pub fn masked(value: &str) -> Self {
        let mut secret = String::with_capacity(SECRET_CAPACITY.max(value.len()));
        secret.push_str(value);
        Input {
            cursor: secret.len(),
            value: secret,
            echo: Echo::Masked,
            shown: String::new(),
        }
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn set(&mut self, value: &str) {
        self.value.clear();
        self.value.push_str(value);
        self.cursor = self.value.len();
    }

    pub fn clear(&mut self) {
        match self.echo {
            Echo::Plain => self.value.clear(),
            Echo::Masked => self.value.zeroize(),
        }
        self.cursor = 0;
    }

    pub fn take_secret(&mut self) -> Zeroizing<String> {
        self.cursor = 0;
        Zeroizing::new(mem::take(&mut self.value))
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    pub fn paste(&mut self, text: &str) {
        let tail = Zeroizing::new(self.value.split_off(self.cursor));
        self.grow(text.len() + tail.len());
        self.value.extend(text.chars().filter(|c| !c.is_control()));
        self.cursor = self.value.len();
        self.value.push_str(&tail);
    }

    fn grow(&mut self, additional: usize) {
        if self.echo == Echo::Plain || self.value.capacity() - self.value.len() >= additional {
            return;
        }
        let needed = self.value.len().saturating_add(additional);
        let mut grown = String::with_capacity(needed.max(self.value.capacity().saturating_mul(2)));
        grown.push_str(&self.value);
        mem::replace(&mut self.value, grown).zeroize();
    }

    pub fn handle(&mut self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return self.handle_chord(key.code);
        }
        match key.code {
            KeyCode::Char(c) => {
                self.grow(c.len_utf8());
                self.value.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            KeyCode::Backspace => {
                if let Some(c) = self.before().chars().next_back() {
                    self.cursor -= c.len_utf8();
                    self.value.remove(self.cursor);
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.value.len() {
                    self.value.remove(self.cursor);
                }
            }
            KeyCode::Left => {
                if let Some(c) = self.before().chars().next_back() {
                    self.cursor -= c.len_utf8();
                }
            }
            KeyCode::Right => {
                if let Some(c) = self.after().chars().next() {
                    self.cursor += c.len_utf8();
                }
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.value.len(),
            _ => return false,
        }
        true
    }

    fn handle_chord(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Char('u') => {
                self.value.replace_range(..self.cursor, "");
                self.cursor = 0;
            }
            KeyCode::Char('k') => self.value.truncate(self.cursor),
            KeyCode::Char('a') => self.cursor = 0,
            KeyCode::Char('e') => self.cursor = self.value.len(),
            KeyCode::Char('w') | KeyCode::Backspace => {
                let before = self.before().trim_end();
                let start = before
                    .rsplit_once(char::is_whitespace)
                    .map_or(0, |(_, word)| before.len() - word.len());
                self.value.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            _ => return false,
        }
        true
    }

    fn before(&self) -> &str {
        self.value.get(..self.cursor).unwrap_or_default()
    }

    fn after(&self) -> &str {
        self.value.get(self.cursor..).unwrap_or_default()
    }

    pub fn line(&mut self, theme: &Theme, width: u16, active: bool) -> Line<'_> {
        let style = theme.input();
        let width = usize::from(width);
        self.shown.clear();
        let (before, after) = match self.echo {
            Echo::Plain => (self.before(), self.after()),
            Echo::Masked => {
                let n = self.before().chars().count();
                let m = self.after().chars().count();
                self.shown.extend(repeat_n(MASK, n + m));
                self.shown
                    .split_at_checked(n * MASK.len_utf8())
                    .unwrap_or((&self.shown, ""))
            }
        };
        let used = before.width() + after.width() + usize::from(active);
        let before = skip_columns(before, used.saturating_sub(width));
        let mut spans = Vec::with_capacity(3);
        spans.push(Span::styled(before, style));
        if active {
            spans.push(Span::styled(CURSOR, style.fg(theme.brand)));
        }
        spans.push(Span::styled(if used == 0 { BLANK } else { after }, style));
        Line::from(spans).style(style)
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        if self.echo == Echo::Masked {
            self.value.zeroize();
        }
    }
}

fn skip_columns(text: &str, columns: usize) -> &str {
    if columns == 0 {
        return text;
    }
    let mut skipped = 0;
    for (pos, c) in text.char_indices() {
        if skipped >= columns {
            return text.get(pos..).unwrap_or_default();
        }
        skipped += UnicodeWidthChar::width(c).unwrap_or(0);
    }
    ""
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/widgets/input/tests.rs"]
mod tests;
