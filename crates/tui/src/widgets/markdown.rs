/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt::Write;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;
use crate::widgets::chrome::{pad, wrap_at};

const BULLET: &str = "  • ";
const FENCE: &str = "```";
const CODE_INDENT: &str = "    ";
const CONTINUES: &str = " \\";
const UNSPLIT: [char; 3] = ['\'', '"', '#'];

struct Fence<'a> {
    indent: &'a str,
    shell: bool,
}

impl Fence<'_> {
    fn push(&self, raw: &str, width: usize, style: Style, out: &mut Vec<Line<'static>>) {
        let line = raw
            .strip_prefix(self.indent)
            .unwrap_or_else(|| raw.trim_start())
            .trim_end();
        let mut rest = line.trim_start();
        let own = line.strip_suffix(rest).unwrap_or_default();
        let mut lead = CODE_INDENT.len() + own.len();
        let splits = self.shell && !rest.contains(UNSPLIT);
        loop {
            let split = (splits && lead + rest.width() > width)
                .then(|| {
                    let (head, tail) =
                        wrap_at(rest, width.saturating_sub(lead + CONTINUES.width()).max(1));
                    if rest
                        .get(head.len()..)
                        .is_some_and(|after| after.starts_with(' '))
                    {
                        Some((head, tail))
                    } else {
                        rest.split_once(' ')
                    }
                })
                .flatten()
                .map(|(head, tail)| (head, tail.trim_start()))
                .filter(|(_, tail)| !tail.is_empty());
            let shown = split.map_or(rest, |(head, _)| head);
            let mut code = String::with_capacity(lead + shown.len() + CONTINUES.len());
            code.push_str(pad(lead));
            code.push_str(shown);
            let Some((_, tail)) = split else {
                out.push(Line::styled(code, style));
                break;
            };
            code.push_str(CONTINUES);
            out.push(Line::styled(code, style));
            rest = tail;
            lead = CODE_INDENT.len() + own.len() + CODE_INDENT.len();
        }
    }
}

pub fn render(source: &str, theme: &Theme, width: usize, out: &mut Vec<Line<'static>>) {
    let mut paragraph = String::new();
    let mut fence = None;
    let code = Style::new().fg(theme.accent);
    for raw in source.lines() {
        let line = raw.trim();
        if let Some(info) = line.strip_prefix(FENCE) {
            flush(&mut paragraph, theme, out);
            fence = match fence {
                Some(_) => None,
                None => Some(Fence {
                    indent: raw.strip_suffix(raw.trim_start()).unwrap_or_default(),
                    shell: hashify::set!(info.trim().as_bytes(), "sh", "shell", "bash", "console"),
                }),
            };
            continue;
        }
        if let Some(fence) = &fence {
            fence.push(raw, width, code, out);
            continue;
        }
        if line.is_empty() {
            flush(&mut paragraph, theme, out);
            if out.last().is_some_and(|last| last.width() > 0) {
                out.push(Line::default());
            }
            continue;
        }
        if let Some(row) = table_row(line) {
            flush(&mut paragraph, theme, out);
            if let Some(row) = row {
                let mut spans = Vec::new();
                inline(row, theme.text(), theme, &mut spans);
                out.push(Line::from(spans));
            }
            continue;
        }
        if let Some((marker, text)) = list_item(line) {
            flush(&mut paragraph, theme, out);
            let mut spans = vec![Span::styled(marker, theme.muted())];
            inline(text, theme.text(), theme, &mut spans);
            out.push(Line::from(spans));
            continue;
        }
        if let Some(heading) = heading(line) {
            flush(&mut paragraph, theme, out);
            let mut spans = Vec::new();
            inline(heading, theme.title(), theme, &mut spans);
            out.push(Line::from(spans));
            continue;
        }
        if !paragraph.is_empty() {
            paragraph.push(' ');
        }
        paragraph.push_str(line);
    }
    flush(&mut paragraph, theme, out);
    while out.last().is_some_and(|last| last.width() == 0) {
        out.pop();
    }
}

pub fn hanging(line: &Line<'_>) -> usize {
    let Some(first) = line.spans.first() else {
        return 0;
    };
    let content: &str = &first.content;
    let marker = content.trim();
    let listed = line.spans.len() > 1
        && (marker == BULLET.trim()
            || marker.strip_suffix('.').is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
            }));
    if listed {
        content.width()
    } else {
        content.len() - content.trim_start().len()
    }
}

fn flush(paragraph: &mut String, theme: &Theme, out: &mut Vec<Line<'static>>) {
    if paragraph.is_empty() {
        return;
    }
    let mut spans = Vec::new();
    inline(paragraph, theme.text(), theme, &mut spans);
    out.push(Line::from(spans));
    paragraph.clear();
}

fn table_row(line: &str) -> Option<Option<&str>> {
    let inner = line.strip_prefix('|')?;
    let inner = inner.strip_suffix('|').unwrap_or(inner).trim();
    let rule = inner
        .bytes()
        .all(|b| matches!(b, b'-' | b':' | b'|' | b' '));
    Some((!rule).then_some(inner))
}

fn list_item(line: &str) -> Option<(Cow<'static, str>, &str)> {
    if let Some(text) = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("+ "))
    {
        return Some((Cow::Borrowed(BULLET), text));
    }
    let (number, text) = line.split_once(". ")?;
    if number.is_empty() || number.len() > 3 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut marker = String::with_capacity(number.len() + 4);
    let _ = write!(marker, "  {number}. ");
    Some((Cow::Owned(marker), text))
}

fn heading(line: &str) -> Option<&str> {
    let text = line.trim_start_matches('#');
    (text.len() < line.len() && line.len() - text.len() <= 6)
        .then(|| text.strip_prefix(' '))
        .flatten()
}

fn inline(text: &str, base: Style, theme: &Theme, spans: &mut Vec<Span<'static>>) {
    let code = Style::new().fg(theme.accent);
    let link = Style::new()
        .fg(theme.accent)
        .add_modifier(Modifier::UNDERLINED);
    let mut rest = text;
    while !rest.is_empty() {
        let Some((before, after)) = rest.split_once(['`', '*', '_', '[', '|']) else {
            push(spans, rest, base);
            break;
        };
        let marker = rest.as_bytes().get(before.len()).copied();
        let parsed = match marker {
            Some(b'`') => after
                .split_once('`')
                .map(|(inner, tail)| (inner, code, None, tail)),
            Some(b'*') => match after.strip_prefix('*') {
                Some(bold) => bold
                    .split_once("**")
                    .map(|(inner, tail)| (inner, base.add_modifier(Modifier::BOLD), None, tail)),
                None => emphasis(after, '*', base),
            },
            Some(b'_') if before.is_empty() || before.ends_with(' ') => emphasis(after, '_', base),
            Some(b'[') => after.split_once("](").and_then(|(label, tail)| {
                let (url, tail) = tail.split_once(')')?;
                Some((label, link, Some(url), tail))
            }),
            Some(b'|') => Some(("│", theme.muted(), None, after)),
            _ => None,
        };
        match parsed {
            Some((inner, style, url, tail)) if !inner.is_empty() => {
                push(spans, before, base);
                push(spans, inner, style);
                if let Some(url) = url.filter(|url| *url != inner) {
                    push(spans, " <", theme.muted());
                    push(spans, url, theme.muted());
                    push(spans, ">", theme.muted());
                }
                rest = tail;
            }
            _ => {
                let consumed = rest.len() - after.len();
                push(spans, rest.get(..consumed).unwrap_or(rest), base);
                rest = after;
            }
        }
    }
}

fn emphasis(after: &str, marker: char, base: Style) -> Option<(&str, Style, Option<&str>, &str)> {
    if after.starts_with(' ') {
        return None;
    }
    after
        .split_once(marker)
        .filter(|(inner, _)| !inner.ends_with(' '))
        .map(|(inner, tail)| (inner, base.add_modifier(Modifier::ITALIC), None, tail))
}

fn push(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    spans.push(Span::styled(text.to_owned(), style));
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/widgets/markdown/tests.rs"]
mod tests;
