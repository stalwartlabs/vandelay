/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt::Write;
use std::mem;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout as Split, Margin, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;
use vandelay_engine::logging::LogLevel;
use vandelay_engine::types::ObjectType;
use vandelay_migrate::flow::api::FinishStep;
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::{ActionView, Block, ChoiceView, StepView, SummaryRow};

use super::log::{Feed, Follow};
use super::preview::{Body, Preview};
use super::{Entry, Layout, Ops, Picks, finish_warning, key_label};
use crate::screens::step::{LabelColumn, Lines, NO_MARKER};
use crate::text::LOCALE;
use crate::theme::{self, Theme};
use crate::widgets::chrome::{centered, clear_popup, pad, wrap_lines};
use crate::widgets::spinner;
use crate::widgets::table::TableView;

const LOG_HEIGHT: u16 = 8;
const MIN_PANE: u16 = 4;
const BORDER: u16 = 2;
const GUTTER: u16 = 4;
pub(super) const LOG_MIN: u16 = 6;
const TILE_GAP: &str = "   ";
const TABLE_MIN: u16 = 7;
const TABLE_CHROME: u16 = 3;
const TABLE_FLOOR: u16 = TABLE_CHROME + 1;
const ACTIONS: &str = " Actions ";
const ACTIONS_CUT: &str = " Actions (more than fit; ? lists the keys) ";
const ACTIONS_CUT_KEYS: &str = " Actions (more than fit:";
const ACTIONS_CUT_END: &str = "; ? lists them) ";
const FEED_TITLE: &str = " Warnings and errors ";
const FEED_EMPTY: &str = "no warnings or errors yet";
const LOG_FOLLOWING: &str = " Log (following) ";
const LOG_PAUSED: &str = " Log (paused, L follows) ";
const LOG_EMPTY: &str = "no log lines yet";
const LOG_FAILED: &str = "log unavailable, asking again: ";
const PREVIEW_TITLE: &str = " Preview: ";
const PREVIEW_SUMMARY: &str = "Archive summary";
const PREVIEW_KEYS: &str = " (t T views, v log) ";
const PREVIEW_PAGED: &str = " (t T views, [ ] pages, v log) ";
const PREVIEW_WAITING: &str = "asking for the preview";
const PREVIEW_BUSY: &str = "the account's archive is busy; asking again";
const PROJECT: &str = "project";
const ACCOUNT: &str = "account ";
const FINISH_STEPS: &str = "Finish steps: ";
const DEPTH: &str = "Verify depth: ";
const NONE: &str = "none";
const CHECKED: &str = "[x] ";
const UNCHECKED: &str = "[ ] ";
const GOTO_TITLE: &str = " Open account ";
const GOTO_LABEL: &str = "Address ";
const DOMAIN_LABEL: &str = "Domain ";
const GOTO_WIDTH: u16 = 96;
const GOTO_HEIGHT: u16 = 3;
const MORE_BELOW: &str = " more lines below ";

pub struct Scrolled {
    pub lines: usize,
    pub height: u16,
}

enum Part {
    Head,
    Table,
    Actions,
    Rest,
}

impl From<&Block> for Part {
    fn from(block: &Block) -> Part {
        match block {
            Block::Notice { .. } | Block::Summary { .. } | Block::Checks { .. } => Part::Head,
            Block::Table { .. } => Part::Table,
            Block::Actions { .. } => Part::Actions,
            Block::Fields { .. }
            | Block::Overrides { .. }
            | Block::TypeCounts { .. }
            | Block::Guide { .. }
            | Block::Downloads { .. } => Part::Rest,
        }
    }
}

pub struct Content<'s> {
    pub view: &'s StepView,
    pub tables: &'s mut [TableView],
}

impl Ops {
    pub fn render(
        &mut self,
        content: Content<'_>,
        frame: &mut Frame,
        area: Rect,
        theme: &Theme,
        busy: Option<u64>,
        scroll: &mut u16,
    ) -> Scrolled {
        let Content {
            view,
            tables: shown,
        } = content;
        let width = inner_width(area);
        let tiles = self.layout == Layout::Dashboard;
        let mut head = Lines::new(theme, width);
        let mut rest = Lines::new(theme, width);
        let mut tables = Vec::new();
        for block in &view.blocks {
            if let Block::Notice { msg, .. } = block
                && let Some(step) = finish_warning(*msg)
                && !self.picks.finish.is_some_and(|steps| steps.contains(step))
            {
                continue;
            }
            let into = match Part::from(block) {
                Part::Head => &mut head,
                Part::Rest => &mut rest,
                Part::Table => {
                    tables.push(block);
                    continue;
                }
                Part::Actions => continue,
            };
            if !into.lines.is_empty() {
                into.lines.push(Line::default());
            }
            match block {
                Block::Summary { rows } if tiles => tile_lines(&mut into.lines, rows, theme, width),
                Block::Summary { rows } => summary_lines(&mut into.lines, rows, theme, width),
                Block::Checks { rows } if self.layout == Layout::Preflight => {
                    into.problems_first(rows);
                }
                block => into.block(block),
            }
        }
        if !rest.lines.is_empty() {
            if !head.lines.is_empty() {
                head.lines.push(Line::default());
            }
            head.lines.append(&mut rest.lines);
        }
        let ActionLines {
            mut lines,
            choices,
            keys,
        } = if self.finished {
            ActionLines::default()
        } else {
            action_lines(self.layout, view, self.picks, theme, width)
        };
        let log = match self.layout {
            Layout::Dashboard if self.feed().is_some() => Some(Constraint::Length(LOG_HEIGHT)),
            Layout::Account if self.follow().is_some() => Some(Constraint::Fill(1)),
            _ => None,
        };
        let log_height = match log {
            Some(Constraint::Length(height)) if !tables.is_empty() => height,
            _ => 0,
        };
        let count = u16::try_from(tables.len()).unwrap_or(u16::MAX);
        let pills = match lines.len() {
            0 => 0,
            rows => u16::try_from(rows)
                .unwrap_or(u16::MAX)
                .saturating_add(BORDER),
        };
        let full = pills.saturating_add(u16::try_from(choices.len()).unwrap_or(u16::MAX));
        let spare = area
            .height
            .saturating_sub(log_height)
            .saturating_sub(MIN_PANE);
        let actions_height = if pills == 0 {
            0
        } else if full.saturating_add(count.saturating_mul(TABLE_MIN)) <= spare {
            full
        } else {
            pills.min(spare.saturating_sub(count.saturating_mul(MIN_PANE)))
        };
        if actions_height >= full {
            lines.extend(choices);
        }
        let wants: Vec<Option<u16>> = tables
            .iter()
            .map(|block| match block {
                Block::Table { table, .. } => shown
                    .iter()
                    .find(|view| view.id() == *table)?
                    .wanted_rows()
                    .map(|rows| rows.saturating_add(TABLE_CHROME)),
                _ => None,
            })
            .collect();
        let beside = area
            .height
            .saturating_sub(log_height)
            .saturating_sub(actions_height);
        let tables_fit = wants
            .iter()
            .try_fold(0u16, |sum, want| Some(sum.saturating_add((*want)?)))
            .filter(|wanted| *wanted <= beside.saturating_sub(MIN_PANE));
        let cap = if self.layout == Layout::Account {
            area.height
                .saturating_sub(LOG_MIN)
                .saturating_sub(actions_height)
        } else {
            let share = if count > 1 {
                area.height / 3
            } else {
                area.height.saturating_mul(2) / 5
            };
            tables_fit.map_or(share, |wanted| beside.saturating_sub(wanted).max(share))
        };
        let head_rows = u16::try_from(head.lines.len())
            .unwrap_or(u16::MAX)
            .saturating_add(BORDER)
            .clamp(MIN_PANE, cap.max(MIN_PANE))
            .min(beside.saturating_sub(count.saturating_mul(TABLE_FLOOR)))
            .max(MIN_PANE);
        let head_height = if tables.is_empty() && log.is_none() {
            Constraint::Fill(1)
        } else {
            Constraint::Length(head_rows)
        };
        let mut constraints = Vec::with_capacity(tables.len() + 3);
        constraints.push(head_height);
        constraints.extend(
            share_rows(beside.saturating_sub(head_rows), wants)
                .into_iter()
                .map(Constraint::Length),
        );
        if !lines.is_empty() {
            constraints.push(Constraint::Length(actions_height));
        }
        constraints.extend(log);
        let areas = Split::vertical(constraints).split(area);
        let mut areas = areas.iter().copied();
        let head_area = areas.next().unwrap_or(area);
        let title = pane_title(view.title, busy);
        let scrolled = scrolled_pane(frame, head_area, theme, title, head.lines, true, scroll);
        for (block, at) in tables.iter().zip(&mut areas) {
            let found = match block {
                Block::Table {
                    table, selection, ..
                } => shown
                    .iter_mut()
                    .find(|view| view.id() == *table)
                    .map(|view| (view, table.title(), selection.selected)),
                _ => None,
            };
            match found {
                Some((table, title, selected)) => {
                    table_pane(frame, at, theme, table, title, selected);
                }
                None => {
                    let mut lines = Lines::new(theme, inner_width(at));
                    lines.block(block);
                    pane(frame, at, theme, "", lines.lines, false, 0);
                }
            }
        }
        if !lines.is_empty()
            && let Some(at) = areas.next()
        {
            let title = if actions_height < pills {
                cut_title(&keys, usize::from(actions_height.saturating_sub(BORDER)))
            } else {
                Cow::Borrowed(ACTIONS)
            };
            pane(frame, at, theme, title, lines, false, 0);
        }
        if log.is_some()
            && let Some(at) = areas.next()
        {
            self.log_height = usize::from(at.height.saturating_sub(BORDER));
            match (self.preview(), self.follow(), self.feed()) {
                (Some(preview), _, _) => preview_pane(frame, at, theme, preview),
                (None, Some(follow), _) => follow_pane(frame, at, theme, follow),
                (None, None, Some(feed)) => feed_pane(frame, at, theme, feed),
                (None, None, None) => {}
            }
        }
        if let Some((entry, input)) = &mut self.entry {
            let popup = centered(frame.area(), GOTO_WIDTH, GOTO_HEIGHT);
            clear_popup(frame, popup, theme);
            let (title, label) = match *entry {
                Entry::Account => (Cow::Borrowed(GOTO_TITLE), GOTO_LABEL),
                Entry::Domain(action) => {
                    let mut title = String::from(" ");
                    title.push_str(action.label().text(LOCALE));
                    title.push(' ');
                    (Cow::Owned(title), DOMAIN_LABEL)
                }
            };
            let block = theme.popup_block(title, theme.accent);
            let inner = block.inner(popup).inner(Margin::new(1, 0));
            frame.render_widget(block, popup);
            let room = inner
                .width
                .saturating_sub(u16::try_from(label.width()).unwrap_or(0));
            let mut line = Line::from(Span::styled(label, theme.title()));
            line.spans.extend(input.line(theme, room, true).spans);
            frame.render_widget(Paragraph::new(line), inner);
        }
        scrolled
    }
}

fn share_rows(room: u16, wants: Vec<Option<u16>>) -> Vec<u16> {
    let mut order: Vec<(usize, u16)> = wants
        .into_iter()
        .map(|want| want.unwrap_or(u16::MAX))
        .enumerate()
        .collect();
    order.sort_unstable_by_key(|(_, want)| *want);
    let mut left = room;
    let mut open = u16::try_from(order.len()).unwrap_or(u16::MAX);
    for (_, rows) in &mut order {
        *rows = (*rows).min(left / open.max(1));
        left = left.saturating_sub(*rows);
        open = open.saturating_sub(1);
    }
    if let Some((_, rows)) = order.last_mut() {
        *rows = rows.saturating_add(left);
    }
    order.sort_unstable_by_key(|(at, _)| *at);
    order.into_iter().map(|(_, rows)| rows).collect()
}

fn inner_width(area: Rect) -> usize {
    usize::from(area.width.saturating_sub(GUTTER))
}

fn pane_title(title: Msg, busy: Option<u64>) -> String {
    let mut out = String::with_capacity(48);
    out.push(' ');
    title.append(LOCALE, &[], &mut out);
    out.push(' ');
    if let Some(tick) = busy {
        out.push_str(spinner::frame(tick));
        out.push(' ');
    }
    out
}

fn table_pane(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    table: &mut TableView,
    title: Msg,
    selected: u64,
) {
    let block = theme.panel(pane_title(title, None), table.is_focused());
    let inner = block.inner(area).inner(Margin::new(1, 0));
    let mut head = Vec::with_capacity(2);
    if let Some(failure) = table.failure() {
        head.push(Line::styled(
            failure.to_owned(),
            Style::new().fg(theme.level(theme::Level::Error)),
        ));
    }
    head.extend(table.filter_line(theme, inner.width));
    let [top, body] = Split::vertical([
        Constraint::Length(u16::try_from(head.len()).unwrap_or(u16::MAX)),
        Constraint::Fill(1),
    ])
    .areas(inner);
    frame.render_widget(Paragraph::new(head), top);
    table.render(frame, body, theme);
    let mut status = String::from(" ");
    table.write_status(&mut status, Some(selected));
    let block = if status.len() > 1 {
        status.push(' ');
        block.title(Line::styled(status, theme.muted()))
    } else {
        block
    };
    frame.render_widget(block, area);
}

fn pane<'a>(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    title: impl Into<Line<'a>>,
    lines: Vec<Line<'a>>,
    focused: bool,
    scroll: u16,
) {
    let block = theme.panel(title, focused);
    let inner = block.inner(area).inner(Margin::new(1, 0));
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn scrolled_pane(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    title: impl Into<Line<'static>>,
    lines: Vec<Line<'static>>,
    focused: bool,
    scroll: &mut u16,
) -> Scrolled {
    let height = area.height.saturating_sub(BORDER);
    let count = lines.len();
    let max = u16::try_from(count.saturating_sub(usize::from(height))).unwrap_or(u16::MAX);
    *scroll = (*scroll).min(max);
    let mut block = theme.panel(title, focused);
    let below = max.saturating_sub(*scroll);
    if below > 0 {
        let mut cue = String::with_capacity(MORE_BELOW.len() + 16);
        let _ = write!(cue, " pgdn: {below}{MORE_BELOW}");
        block = block.title_bottom(Line::from(cue).right_aligned().style(theme.muted()));
    }
    let inner = block.inner(area).inner(Margin::new(1, 0));
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(lines).scroll((*scroll, 0)), inner);
    Scrolled {
        lines: count,
        height,
    }
}

fn summary_lines(out: &mut Vec<Line<'static>>, rows: &[SummaryRow], theme: &Theme, width: usize) {
    out.push(Line::styled(Msg::UiSummary.text(LOCALE), theme.title()));
    let column = LabelColumn::fit(rows.iter().map(|row| row.label.text(LOCALE)), width);
    let mut value = String::new();
    for row in rows {
        let label = row.label.text(LOCALE);
        value.clear();
        let _ = row.value.write(LOCALE, &mut value);
        let mut chunks = wrap_lines(&value, column.room(label, width));
        out.push(Line::from(vec![
            Span::raw(NO_MARKER),
            Span::styled(label, theme.title()),
            Span::raw(column.gap(label)),
            Span::styled(chunks.next().unwrap_or_default().to_owned(), theme.text()),
        ]));
        out.extend(chunks.map(|chunk| {
            Line::from(vec![
                Span::raw(pad(column.width())),
                Span::styled(chunk.to_owned(), theme.text()),
            ])
        }));
    }
}

fn tile_lines(out: &mut Vec<Line<'static>>, rows: &[SummaryRow], theme: &Theme, width: usize) {
    let mut spans = Vec::new();
    let mut used = 0;
    for row in rows {
        let label = row.label.text(LOCALE);
        let mut value = String::new();
        let _ = row.value.write(LOCALE, &mut value);
        let gap = if spans.is_empty() { 0 } else { TILE_GAP.len() };
        let needed = gap + label.width() + 1 + value.width();
        if !spans.is_empty() && used + needed > width {
            out.push(Line::from(mem::take(&mut spans)));
            used = 0;
        }
        if !spans.is_empty() {
            spans.push(Span::raw(TILE_GAP));
            used += TILE_GAP.len();
        }
        spans.push(Span::styled(label, theme.title()));
        spans.push(Span::raw(" "));
        used += label.width() + 1 + value.width();
        spans.push(Span::styled(value, theme.strong()));
    }
    if !spans.is_empty() {
        out.push(Line::from(spans));
    }
}

#[derive(Default)]
struct ActionLines {
    lines: Vec<Line<'static>>,
    choices: Vec<Line<'static>>,
    keys: Vec<(usize, &'static str)>,
}

fn action_lines(
    layout: Layout,
    view: &StepView,
    picks: Picks,
    theme: &Theme,
    width: usize,
) -> ActionLines {
    let mut out = Vec::new();
    let mut choices = Vec::new();
    let mut keys = Vec::new();
    for actions in view.blocks.iter().filter_map(|block| match block {
        Block::Actions { actions } => Some(actions),
        _ => None,
    }) {
        let mut spans = Vec::with_capacity(actions.len() * 2);
        let mut used = 0;
        for (at, found) in actions.iter().enumerate() {
            if shadowed(layout, actions, at, found) {
                continue;
            }
            let pill = pill(layout, found, theme);
            let needed = pill.width();
            if !spans.is_empty() && used + needed > width {
                out.push(Line::from(mem::take(&mut spans)));
                used = 0;
            }
            if let Some(key) = key_label(layout, found.action) {
                keys.push((out.len(), key));
            }
            spans.push(pill);
            spans.push(Span::raw(" "));
            used += needed + 1;
        }
        out.push(Line::from(spans));
        for found in actions {
            choice_lines(&mut choices, found, picks, theme, width);
        }
    }
    ActionLines {
        lines: out,
        choices,
        keys,
    }
}

fn cut_title(keys: &[(usize, &str)], visible: usize) -> Cow<'static, str> {
    let mut hidden = keys
        .iter()
        .filter(|(line, _)| *line >= visible)
        .map(|(_, key)| *key)
        .peekable();
    if hidden.peek().is_none() {
        return Cow::Borrowed(ACTIONS_CUT);
    }
    let mut title = String::from(ACTIONS_CUT_KEYS);
    for key in hidden {
        title.push(' ');
        title.push_str(key);
    }
    title.push_str(ACTIONS_CUT_END);
    Cow::Owned(title)
}

fn shadowed(layout: Layout, actions: &[ActionView], at: usize, found: &ActionView) -> bool {
    let Some(key) = key_label(layout, found.action) else {
        return false;
    };
    actions.iter().enumerate().any(|(other_at, other)| {
        other_at != at
            && key_label(layout, other.action) == Some(key)
            && (other.enabled && !found.enabled || other.enabled == found.enabled && other_at < at)
    })
}

fn pill(layout: Layout, found: &ActionView, theme: &Theme) -> Span<'static> {
    let style = if found.enabled {
        theme.pill
    } else {
        theme.muted()
    };
    let label = found.action.label().text(LOCALE);
    let mut buf = String::with_capacity(label.len() + 8);
    buf.push(' ');
    if let Some(key) = key_label(layout, found.action) {
        let _ = write!(buf, "[{key}] ");
    }
    buf.push_str(label);
    buf.push(' ');
    Span::styled(buf, style)
}

fn choice_lines(
    out: &mut Vec<Line<'static>>,
    found: &ActionView,
    picks: Picks,
    theme: &Theme,
    width: usize,
) {
    let mut buf = String::new();
    match found.choice {
        ChoiceView::Finish { default, eligible } => {
            let default = picks.finish.unwrap_or(default);
            buf.push_str(FINISH_STEPS);
            for step in FinishStep::ALL
                .iter()
                .copied()
                .filter(|step| eligible.contains(*step))
            {
                buf.push_str(if default.contains(step) {
                    CHECKED
                } else {
                    UNCHECKED
                });
                buf.push_str(step.label().text(LOCALE));
                buf.push_str("  ");
            }
            if eligible.is_empty() {
                buf.push_str(NONE);
            }
        }
        ChoiceView::Depth { default } => {
            buf.push_str(DEPTH);
            buf.push_str(picks.depth.unwrap_or(default).label().text(LOCALE));
        }
        ChoiceView::None | ChoiceView::PasswordsDelivered { .. } => return,
    }
    out.extend(
        wrap_lines(buf.trim_end(), width)
            .map(|chunk| Line::styled(chunk.to_owned(), theme.muted())),
    );
}

fn level_style(theme: &Theme, level: LogLevel) -> Style {
    theme::Level::of_log(level).map_or(theme.text(), |level| Style::new().fg(theme.level(level)))
}

fn follow_pane(frame: &mut Frame, area: Rect, theme: &Theme, follow: &Follow) {
    let title = if follow.is_following() {
        LOG_FOLLOWING
    } else {
        LOG_PAUSED
    };
    let rows = usize::from(area.height.saturating_sub(BORDER));
    let height = rows.saturating_sub(usize::from(follow.error().is_some()));
    let mut lines = Vec::with_capacity(rows);
    for line in follow.lines().iter().skip(follow.top(height)).take(height) {
        let mut buf = String::with_capacity(line.text.len() + 16);
        let _ = write!(
            buf,
            "{:02}:{:02}:{:02}Z {:<5} ",
            line.at.hour(),
            line.at.minute(),
            line.at.second(),
            line.level.as_str()
        );
        buf.push_str(&line.text);
        lines.push(Line::styled(buf, level_style(theme, line.level)));
    }
    if lines.is_empty() && height > 0 {
        lines.push(Line::styled(LOG_EMPTY, theme.muted()));
    }
    if let Some(error) = follow.error() {
        let mut buf = String::with_capacity(LOG_FAILED.len() + error.len());
        buf.push_str(LOG_FAILED);
        buf.push_str(error);
        lines.push(Line::styled(buf, theme.muted()));
    }
    pane(frame, area, theme, title, lines, true, 0);
}

fn preview_pane(frame: &mut Frame, area: Rect, theme: &Theme, preview: &Preview) {
    let mut title = String::from(PREVIEW_TITLE);
    title.push_str(preview.target().map_or(PREVIEW_SUMMARY, ObjectType::label));
    title.push_str(if preview.is_paged() {
        PREVIEW_PAGED
    } else {
        PREVIEW_KEYS
    });
    let height = usize::from(area.height.saturating_sub(BORDER));
    let lines = match preview.body() {
        Body::Text { text, .. } => text
            .lines()
            .skip(preview.top(height))
            .take(height)
            .map(|line| Line::styled(line, theme.text()))
            .collect(),
        Body::Waiting => vec![Line::styled(PREVIEW_WAITING, theme.muted())],
        Body::Busy => vec![Line::styled(PREVIEW_BUSY, theme.muted())],
        Body::Failed(error) => vec![Line::styled(&**error, theme.muted())],
    };
    pane(frame, area, theme, title, lines, true, 0);
}

fn feed_pane(frame: &mut Frame, area: Rect, theme: &Theme, feed: &Feed) {
    let height = usize::from(area.height.saturating_sub(BORDER));
    let skip = feed.lines().len().saturating_sub(height);
    let mut lines = Vec::with_capacity(height);
    for line in feed.lines().iter().skip(skip) {
        let mut buf = String::with_capacity(line.text.len() + 24);
        match line.account {
            Some(id) => {
                let _ = write!(buf, "{ACCOUNT}{id}");
            }
            None => buf.push_str(PROJECT),
        }
        let _ = write!(buf, "  {:<5} ", line.level.as_str());
        buf.push_str(&line.text);
        lines.push(Line::styled(buf, level_style(theme, line.level)));
    }
    if lines.is_empty() {
        lines.push(Line::styled(FEED_EMPTY, theme.muted()));
    }
    pane(frame, area, theme, FEED_TITLE, lines, false, 0);
}
