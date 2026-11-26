/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::keymap::{Binding, Context, Hint, Idle, Under, code, global, key, resolve};
use crate::theme::{Level, Theme};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, Paragraph};
use std::borrow::Cow;
use std::iter;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const SPACES: &str = "                                                                ";
const HINT_GAP: &str = "  ";
const HEADER_SEP: &str = " │ ";
const LOGO_PILL: &str = " ◆ STALWART VANDELAY ";
const VERSION: &str = concat!(" v", env!("CARGO_PKG_VERSION"), " ");
const STATUS_ICON: &str = "● ";
const HELP_WIDTH: u16 = 96;
const HELP_HEIGHT: u16 = 30;
const HELP_KEY_COLUMN: usize = 12;
const HELP_CLOSES: &str = " any key closes ";
const HELP_SCROLLS: &str = " ↑↓ more keys, any other key closes ";
const POPUP_MARGIN: u16 = 3;
const FLASH_TTL: Duration = Duration::from_secs(4);
const FLASH_ERROR_TTL: Duration = Duration::from_secs(8);

pub fn pad(columns: usize) -> &'static str {
    SPACES.get(..columns.min(SPACES.len())).unwrap_or_default()
}

pub fn clip_into(out: &mut String, text: &str, room: usize) -> usize {
    let used = text.width();
    if used <= room {
        out.push_str(text);
        return used;
    }
    let mut taken = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if taken + w + 1 > room {
            break;
        }
        taken += w;
        out.push(c);
    }
    out.push('…');
    taken + 1
}

pub fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = if width.saturating_add(2 * POPUP_MARGIN) > area.width {
        area.width
    } else {
        width
    };
    area.centered(
        Constraint::Length(width),
        Constraint::Length(height.min(area.height)),
    )
}

pub fn clear_popup(frame: &mut Frame, area: Rect, theme: &Theme) {
    frame.render_widget(Clear, area);
    frame.render_widget(Block::new().style(theme.popup()), area);
}

pub struct Flash {
    pub level: Level,
    pub text: Box<str>,
    pub expires: Option<Instant>,
}

#[derive(Default)]
pub struct FlashSlot {
    current: Option<Flash>,
}

impl FlashSlot {
    pub fn set(&mut self, level: Level, text: impl Into<Box<str>>, now: Instant) {
        let ttl = match level {
            Level::Error if self.is_pinned() => return self.pin(level, text),
            Level::Warn | Level::Info | Level::Ok if self.is_pinned() => return,
            Level::Error | Level::Warn => FLASH_ERROR_TTL,
            Level::Info | Level::Ok => FLASH_TTL,
        };
        self.current = Some(Flash {
            level,
            text: text.into(),
            expires: Some(now + ttl),
        });
    }

    pub fn pin(&mut self, level: Level, text: impl Into<Box<str>>) {
        self.current = Some(Flash {
            level,
            text: text.into(),
            expires: None,
        });
    }

    pub fn unpin(&mut self, now: Instant) {
        if let Some(flash) = self.current.as_mut().filter(|f| f.expires.is_none()) {
            flash.expires = Some(now + FLASH_ERROR_TTL);
        }
    }

    pub fn clear_if(&mut self, stale: impl FnOnce(&Flash) -> bool) {
        if self
            .current
            .as_ref()
            .is_some_and(|flash| flash.expires.is_some() && stale(flash))
        {
            self.current = None;
        }
    }

    fn is_pinned(&self) -> bool {
        self.current.as_ref().is_some_and(|f| f.expires.is_none())
    }

    pub fn get(&self) -> Option<&Flash> {
        self.current.as_ref()
    }

    pub fn expire(&mut self, now: Instant) -> bool {
        if self
            .current
            .as_ref()
            .and_then(|f| f.expires)
            .is_some_and(|at| at <= now)
        {
            self.current = None;
            return true;
        }
        false
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.current.as_ref().and_then(|f| f.expires)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HelpAction {
    Up,
    Down,
}

const HELP_KEYS: &[Binding<HelpAction>] = &[
    Binding {
        keys: &[code(KeyCode::Up), key('k')],
        action: HelpAction::Up,
    },
    Binding {
        keys: &[code(KeyCode::Down), key('j')],
        action: HelpAction::Down,
    },
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HelpScroll {
    top: u16,
    max: u16,
}

impl HelpScroll {
    pub fn scroll(&mut self, event: KeyEvent) -> bool {
        if self.max == 0 {
            return false;
        }
        match resolve(HELP_KEYS, event) {
            Some(HelpAction::Up) => self.top = self.top.saturating_sub(1),
            Some(HelpAction::Down) => self.top = self.top.saturating_add(1).min(self.max),
            None => return false,
        }
        true
    }
}

pub struct Status<'a> {
    pub level: Level,
    pub text: &'a str,
}

#[derive(Clone, Copy)]
pub enum Detail<'a> {
    Path(&'a str),
    Note(&'a str),
}

impl Status<'_> {
    fn push_into(&self, line: &mut Line<'_>, theme: &Theme, room: usize) -> usize {
        if room < 2 {
            return 0;
        }
        let mut text = String::with_capacity(self.text.len());
        let used = clip_into(&mut text, self.text, room);
        let style = Style::new().fg(theme.level(self.level));
        line.push_span(Span::styled(STATUS_ICON, style));
        line.push_span(Span::styled(text, style));
        STATUS_ICON.width() + used
    }
}

impl Detail<'_> {
    fn push_into(self, line: &mut Line<'_>, theme: &Theme, room: usize) {
        let mut shown = String::new();
        if room > 1 && self.clip_into(&mut shown, room) > 0 {
            line.push_span(Span::styled(HEADER_SEP, theme.muted()));
            line.push_span(Span::styled(shown, theme.text()));
        }
    }

    fn needs(self) -> usize {
        let (Detail::Path(text) | Detail::Note(text)) = self;
        match text.width() {
            0 => 0,
            used => used + HEADER_SEP.width() + 1,
        }
    }

    fn clip_into(self, out: &mut String, room: usize) -> usize {
        let (Detail::Path(text) | Detail::Note(text)) = self;
        out.reserve(text.len());
        match self {
            Detail::Path(text) => clip_start_into(out, text, room),
            Detail::Note(text) => clip_into(out, text, room),
        }
    }
}

pub fn header(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    title: &str,
    detail: Detail<'_>,
    status: Option<Status<'_>>,
) {
    let width = usize::from(area.width);
    let mut left = Line::from(vec![
        Span::styled(LOGO_PILL, theme.brand_pill()),
        Span::raw(" "),
        Span::styled(title, theme.title()),
    ]);
    let mut right = Line::default();
    let whole = left.width()
        + detail.needs()
        + status
            .as_ref()
            .map_or(0, |status| STATUS_ICON.width() + status.text.width() + 2);
    let version = if whole <= width && whole + VERSION.width() > width {
        ""
    } else {
        VERSION
    };
    let mut right_width = version.width();
    let detail_room = |used: usize| width.saturating_sub(used + HEADER_SEP.width() + 1);
    let status_room = |used: usize| width.saturating_sub(used + STATUS_ICON.width() + 2);
    match status {
        Some(status) if matches!(status.level, Level::Warn | Level::Error) => {
            right_width +=
                status.push_into(&mut right, theme, status_room(left.width() + right_width));
            let room = detail_room(left.width() + right_width);
            detail.push_into(&mut left, theme, room);
        }
        status => {
            let room = detail_room(left.width() + right_width);
            detail.push_into(&mut left, theme, room);
            if let Some(status) = status {
                right_width +=
                    status.push_into(&mut right, theme, status_room(left.width() + right_width));
            }
        }
    }
    right.push_span(Span::styled(version, theme.muted()));
    let right_width = u16::try_from(right_width).unwrap_or(0).min(area.width);
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(right_width)]).areas(area);
    frame.render_widget(Paragraph::new(left), left_area);
    frame.render_widget(Paragraph::new(right.right_aligned()), right_area);
}

fn clip_start_into(out: &mut String, text: &str, room: usize) -> usize {
    let used = text.width();
    if used <= room {
        out.push_str(text);
        return used;
    }
    if room < 2 {
        return 0;
    }
    let mut taken = 1;
    let mut start = text.len();
    for (index, c) in text.char_indices().rev() {
        let w = c.width().unwrap_or(0);
        if taken + w > room {
            break;
        }
        taken += w;
        start = index;
    }
    out.push('…');
    out.push_str(text.get(start..).unwrap_or_default());
    taken
}

impl Context {
    pub fn help_key(self) -> &'static str {
        if self.types_question_mark() {
            "F1"
        } else {
            "?"
        }
    }

    pub fn footer(
        self,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        under: Option<Under>,
        idle: Idle,
        flash: Option<&Flash>,
    ) {
        let name = self.name();
        let flash_width = flash.map_or(0, |f| f.text.width() + 3);
        let budget = usize::from(area.width).saturating_sub(flash_width + name.width() + 3);
        let help_label = self.help_key();
        let help = hint_width(help_label, "help");
        let mut line = Line::from(vec![
            Span::styled(" ", theme.pill),
            Span::styled(name, theme.pill),
            Span::styled(" ", theme.pill),
            Span::raw(" "),
        ]);
        let mut used = 0;
        for (label, short) in self
            .hints()
            .iter()
            .enumerate()
            .filter(|(at, _)| !idle.hides(*at))
            .map(|(_, hint)| hint)
            .chain(under.into_iter().flat_map(Under::hints))
            .filter_map(|hint| hint.footer.map(|short| (hint.label, short)))
        {
            let width = hint_width(label, short);
            if used + width + help > budget {
                break;
            }
            used += width;
            push_hint(&mut line, theme, label, short);
        }
        if used + help <= budget {
            push_hint(&mut line, theme, help_label, "help");
        }
        frame.render_widget(Paragraph::new(line), area);
        if let Some(flash) = flash {
            let color = theme.level(flash.level);
            let room = usize::from(area.width).saturating_sub(name.width() + 3 + 3);
            let text = if flash.text.width() <= room {
                Cow::Borrowed(flash.text.as_ref())
            } else {
                let mut clipped = String::with_capacity(flash.text.len());
                clip_into(&mut clipped, &flash.text, room);
                Cow::Owned(clipped)
            };
            let line = Line::from(vec![
                Span::styled(
                    flash.level.icon(),
                    Style::new().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(text, Style::new().fg(color)),
                Span::raw(" "),
            ]);
            frame.render_widget(Paragraph::new(line.right_aligned()), area);
        }
    }

    pub fn help_overlay(
        self,
        frame: &mut Frame,
        theme: &Theme,
        under: Option<Under>,
        scroll: &mut HelpScroll,
    ) {
        let screen = frame.area();
        let above_footer = Rect {
            height: screen.height.saturating_sub(1),
            ..screen
        };
        let area = centered(above_footer, HELP_WIDTH, HELP_HEIGHT);
        clear_popup(frame, area, theme);
        let inner = Block::bordered().inner(area).inner(Margin::new(1, 0));
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                .spacing(2)
                .areas(inner);
        let key_column = HELP_KEY_COLUMN.min(usize::from(left.width) / 3);
        let mut text = hint_lines(theme, self.name(), self.hints(), key_column, left.width);
        if let Some(under) = under {
            text.lines.push(Line::raw(""));
            text.lines.extend(
                hint_lines(
                    theme,
                    under.context.name(),
                    under.hints(),
                    key_column,
                    left.width,
                )
                .lines,
            );
        }
        if self.types_question_mark() {
            key_lines(
                &mut text,
                theme,
                "F1",
                "help (? is typed here)",
                key_column,
                left.width,
            );
        }
        let screen_keys = text;
        let key_column = HELP_KEY_COLUMN.min(usize::from(right.width) / 3);
        let mut text = hint_lines(theme, "Global", global::HINTS, key_column, right.width);
        text.lines.push(Line::raw(""));
        text.lines.push(Line::styled("Conventions", theme.title()));
        for (key, desc) in [
            ("vim + arrows", "both work everywhere"),
            (
                "capitals",
                "act on the migration; lowercase keys show, move, pause or stop",
            ),
            (
                "capital Y",
                "confirms an action that asks first; Complete and Finish ask for the account count",
            ),
            ("? F1", "help; F1 also while typing, where ? is a character"),
            ("esc", "closes the topmost layer or goes back"),
            ("^x", "means Ctrl+x, S- means Shift"),
            ("^u ^a ^e", "clear, start, end of a text field"),
            ("tab", "next unit while editing a size or duration"),
        ] {
            key_lines(&mut text, theme, key, desc, key_column, right.width);
        }
        let longest = screen_keys.lines.len().max(text.lines.len());
        scroll.max =
            u16::try_from(longest.saturating_sub(usize::from(inner.height))).unwrap_or(u16::MAX);
        scroll.top = scroll.top.min(scroll.max);
        let closes = if scroll.max == 0 {
            HELP_CLOSES
        } else {
            HELP_SCROLLS
        };
        let block = theme
            .popup_block(" Keys ", theme.accent)
            .title_bottom(Line::from(closes).right_aligned().style(theme.muted()));
        frame.render_widget(block, area);
        frame.render_widget(Paragraph::new(screen_keys).scroll((scroll.top, 0)), left);
        frame.render_widget(Paragraph::new(text).scroll((scroll.top, 0)), right);
    }
}

fn hint_width(label: &str, desc: &str) -> usize {
    label.width() + 1 + desc.width() + HINT_GAP.len()
}

fn push_hint<'a>(line: &mut Line<'a>, theme: &Theme, label: &'a str, desc: &'a str) {
    line.push_span(Span::styled(label, theme.key));
    line.push_span(Span::styled(" ", theme.muted()));
    line.push_span(Span::styled(desc, theme.muted()));
    line.push_span(Span::raw(HINT_GAP));
}

fn key_lines<'a>(
    text: &mut Text<'a>,
    theme: &Theme,
    key: &'a str,
    desc: &'a str,
    key_column: usize,
    width: u16,
) {
    let indent = key_column.max(key.width()) + HINT_GAP.len();
    let room = usize::from(width).saturating_sub(indent).max(1);
    let mut chunks = wrap_lines(desc, room);
    if let Some(chunk) = chunks.next() {
        text.lines.push(Line::from(vec![
            Span::raw(pad(key_column.saturating_sub(key.width()))),
            Span::styled(key, theme.key),
            Span::raw(HINT_GAP),
            Span::styled(chunk, theme.text()),
        ]));
    }
    text.lines.extend(chunks.map(|chunk| {
        Line::from(vec![
            Span::raw(pad(indent)),
            Span::styled(chunk, theme.text()),
        ])
    }));
}

pub fn wrap_lines(text: &str, width: usize) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    iter::from_fn(move || {
        let (head, tail) = wrap_at(rest?, width);
        rest = (!tail.is_empty()).then_some(tail);
        Some(head)
    })
}

pub fn wrap_at(text: &str, room: usize) -> (&str, &str) {
    let mut used = 0;
    let mut space = None;
    for (index, c) in text.char_indices() {
        used += c.width().unwrap_or(0);
        if used > room {
            let split = match space {
                Some(space) => text
                    .split_at_checked(space)
                    .map(|(head, tail)| (head, tail.strip_prefix(' ').unwrap_or(tail))),
                None => text.split_at_checked(index.max(c.len_utf8())),
            };
            return split.unwrap_or((text, ""));
        }
        if c == ' ' && index > 0 {
            space = Some(index);
        }
    }
    (text, "")
}

fn hint_lines<'a>(
    theme: &Theme,
    title: &'a str,
    hints: impl IntoIterator<Item = &'a Hint>,
    key_column: usize,
    width: u16,
) -> Text<'a> {
    let hints = hints.into_iter();
    let mut text = Text::from(Vec::with_capacity(hints.size_hint().0 + 2));
    text.lines.push(Line::styled(title, theme.title()));
    text.lines.push(Line::raw(""));
    for hint in hints {
        key_lines(&mut text, theme, hint.label, hint.desc, key_column, width);
    }
    text
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/widgets/chrome/tests.rs"]
mod tests;
