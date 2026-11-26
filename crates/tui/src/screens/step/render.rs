/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as Panel, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;
use vandelay_migrate::flow::id::{GuideId, StepId, TableId};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::table::Row as TableRow;
use vandelay_migrate::flow::value::Origin;
use vandelay_migrate::flow::view::{
    ActionView, Block, CheckRow, CheckStatus, DownloadTarget, DownloadView, Issue, Level, Nav,
    OverrideView, StepView, SummaryRow, TypeCountRow,
};

use super::{Overlay, Scroll, Step, key_label, lists_discovered};
use crate::form::{BOOL_OFF, BOOL_ON, Editor, Form, Row, secret_label};
use crate::screens::ops::Content;
use crate::text::LOCALE;
use crate::theme::{self, Theme};
use crate::widgets::chrome::{centered, clear_popup, clip_into, pad, wrap_at, wrap_lines};
use crate::widgets::table::{NEEDS_RUNNER, TableView};
use crate::widgets::{markdown, spinner};

const LABEL_WIDTH: usize = 30;
const LABEL_MAX: usize = 48;
const LABEL_GAP: usize = 1;
pub(super) const MARKER: &str = "› ";
pub(crate) const NO_MARKER: &str = "  ";
const INDENT: usize = 4;
const CHOICE_OPEN: &str = "◂ ";
const CHOICE_CLOSE: &str = " ▸";
const CHOICE_NONE: &str = "none chosen";
const ACTIONS: &str = "Actions";
const ADVANCED_KEY: &str = "  a ";
const ADVANCED_HIDDEN: &str = "shows them";
const GUIDE_KEY: &str = "g ";
const GUIDE_TEASER: &str = "guide: ";
const GUIDE_JOIN: &str = ", ";
const GUIDE_CLOSES: &str = " ↑↓ scroll, any other key closes ";
const GUIDE_WIDTH: u16 = 100;
const ROW_CLOSES: &str = " any key closes ";
const SECRET_SYNTAX: &str = " · env:NAME | file:PATH | ask";
const BACK_KEY: &str = " esc";
const BACK_ARROW: &str = " ‹ ";
const NEXT_ARROW: &str = " › ";
const NEXT_KEY: &str = "enter ";
const NAV_GAP: usize = 4;
const TABLE_ROWS: u16 = 10;
const OVERLAY_WIDTH: u16 = 96;
const DETECT_HEIGHT: u16 = 5;
const DETECT_FIELD_MIN: u16 = 24;
const COUNT_GAP: usize = 2;
const NO_RESULT: &str = "· ";
const BADGE_GAP: &str = "  ";

fn urgency(status: CheckStatus) -> u8 {
    match status {
        CheckStatus::Error => 0,
        CheckStatus::Warn => 1,
        CheckStatus::Pending => 2,
        CheckStatus::Ok | CheckStatus::Absent => 3,
    }
}

impl Step {
    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme, busy: Option<u64>) {
        if let Some(ops) = &mut self.ops {
            let content = Content {
                view: &self.view,
                tables: &mut self.tables,
            };
            let shown = ops.render(content, frame, area, theme, busy, &mut self.scroll);
            self.lines = shown.lines;
            self.height = shown.height;
            match &mut self.overlay {
                Overlay::Cli => cli_overlay(frame, theme, &self.view.cli),
                Overlay::Guide(scroll) => guide_overlay(frame, theme, &self.view, scroll),
                Overlay::Row(shown, scroll) => {
                    row_overlay(frame, theme, shown.0, &shown.1, scroll);
                }
                Overlay::None | Overlay::Detect(_) | Overlay::DetectHeld => {}
            }
            return;
        }
        let mut title = String::with_capacity(48);
        title.push(' ');
        self.view.title.append(LOCALE, &[], &mut title);
        title.push(' ');
        if let Some(tick) = busy {
            title.push_str(spinner::frame(tick));
            title.push(' ');
        }
        let block = nav_block(theme.panel(title, true), &self.view.nav, theme, area.width);
        let inner = block.inner(area).inner(Margin::new(1, 0));
        frame.render_widget(block, area);
        let width = usize::from(inner.width);
        let mut out = Lines::new(theme, width);
        let focus_line = out.step(&self.view, &mut self.form, &mut self.tables);
        self.height = inner.height;
        self.lines = out.lines.len();
        if let Some((first, last)) = focus_line {
            let height = usize::from(inner.height.max(1));
            let scroll = usize::from(self.scroll);
            let scroll = if first < scroll {
                first
            } else if last >= scroll + height {
                (last + 1).saturating_sub(height).min(first)
            } else {
                scroll
            };
            self.scroll = u16::try_from(scroll).unwrap_or(u16::MAX);
        }
        let max = self.lines.saturating_sub(usize::from(inner.height));
        self.scroll = self.scroll.min(u16::try_from(max).unwrap_or(u16::MAX));
        frame.render_widget(Paragraph::new(out.lines).scroll((self.scroll, 0)), inner);
        match &mut self.overlay {
            Overlay::None => {}
            Overlay::Cli => cli_overlay(frame, theme, &self.view.cli),
            Overlay::Guide(scroll) => guide_overlay(frame, theme, &self.view, scroll),
            Overlay::Row(shown, scroll) => row_overlay(frame, theme, shown.0, &shown.1, scroll),
            Overlay::DetectHeld => detect_held_overlay(
                frame,
                theme,
                self.detect_reason().unwrap_or(Msg::UiDetectUnavailable),
            ),
            Overlay::Detect(input) => {
                let popup = centered(frame.area(), OVERLAY_WIDTH, DETECT_HEIGHT);
                clear_popup(frame, popup, theme);
                let block = theme.popup_block(popup_title(Msg::UiDetect), theme.accent);
                let inner = block.inner(popup).inner(Margin::new(1, 0));
                frame.render_widget(block, popup);
                let label = match self.view.step {
                    StepId::Target => Msg::UiDetectTargetInput,
                    _ => Msg::UiDetectInput,
                }
                .text(LOCALE);
                let labelled = u16::try_from(label.width() + 1).unwrap_or(u16::MAX);
                let lines = if labelled.saturating_add(DETECT_FIELD_MIN) <= inner.width {
                    let field = owned(input.line(theme, inner.width - labelled, true));
                    let mut line =
                        Line::from(vec![Span::styled(label, theme.title()), Span::raw(" ")]);
                    line.spans.extend(field.spans);
                    vec![line]
                } else {
                    vec![
                        Line::styled(label, theme.title()),
                        owned(input.line(theme, inner.width, true)),
                    ]
                };
                frame.render_widget(Paragraph::new(lines), inner);
            }
        }
    }
}

fn cli_overlay(frame: &mut Frame, theme: &Theme, cli: &str) {
    let popup = centered(
        frame.area(),
        OVERLAY_WIDTH,
        frame.area().height.saturating_sub(4),
    );
    clear_popup(frame, popup, theme);
    let block = theme.popup_block(popup_title(Msg::UiCliCommand), theme.accent);
    let inner = block.inner(popup).inner(Margin::new(1, 0));
    frame.render_widget(block, popup);
    frame.render_widget(
        Paragraph::new(cli)
            .style(Style::new().fg(theme.accent))
            .wrap(Wrap { trim: false }),
        inner,
    );
}

fn detect_held_overlay(frame: &mut Frame, theme: &Theme, reason: Msg) {
    let width = centered(frame.area(), OVERLAY_WIDTH, 0).width;
    let room = usize::from(width.saturating_sub(4)).max(1);
    let lines: Vec<Line<'_>> = wrap_lines(reason.text(LOCALE), room)
        .map(|row| Line::styled(row, theme.text()))
        .collect();
    let height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let popup = centered(frame.area(), OVERLAY_WIDTH, height);
    clear_popup(frame, popup, theme);
    let block = theme.popup_block(popup_title(Msg::UiDetect), theme.accent);
    let inner = block.inner(popup).inner(Margin::new(1, 0));
    frame.render_widget(block, popup);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn row_overlay(
    frame: &mut Frame,
    theme: &Theme,
    table: TableId,
    row: &TableRow,
    scroll: &mut Scroll,
) {
    let screen = frame.area();
    let width = centered(screen, OVERLAY_WIDTH, 0).width;
    let room = usize::from(width.saturating_sub(4));
    let mut lines = Vec::new();
    let mut value = String::new();
    for (column, cell) in table.columns().iter().zip(&row.cells) {
        lines.push(Line::styled(column.label.text(LOCALE), theme.title()));
        value.clear();
        let _ = cell.write(LOCALE, &mut value);
        lines.extend(
            wrap_lines(&value, room.saturating_sub(INDENT)).map(|chunk| {
                Line::from(vec![
                    Span::raw(pad(INDENT)),
                    Span::styled(chunk.to_owned(), theme.text()),
                ])
            }),
        );
    }
    let height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2)
        .min(screen.height.saturating_sub(2));
    let popup = centered(screen, width, height);
    clear_popup(frame, popup, theme);
    let inner_height = usize::from(height.saturating_sub(2));
    scroll.page = height.saturating_sub(2);
    scroll.max = u16::try_from(lines.len().saturating_sub(inner_height)).unwrap_or(u16::MAX);
    scroll.top = scroll.top.min(scroll.max);
    let closes = if scroll.max == 0 {
        ROW_CLOSES
    } else {
        GUIDE_CLOSES
    };
    let block = theme
        .popup_block(popup_title(table.title()), theme.accent)
        .title_bottom(Line::from(closes).right_aligned().style(theme.muted()));
    let inner = block.inner(popup).inner(Margin::new(1, 0));
    frame.render_widget(block, popup);
    frame.render_widget(Paragraph::new(lines).scroll((scroll.top, 0)), inner);
}

fn guide_overlay(frame: &mut Frame, theme: &Theme, view: &StepView, scroll: &mut Scroll) {
    let screen = frame.area();
    let popup = centered(screen, GUIDE_WIDTH, screen.height.saturating_sub(4));
    clear_popup(frame, popup, theme);
    let block = theme
        .popup_block(popup_title(Msg::UiGuide), theme.accent)
        .title_bottom(
            Line::from(GUIDE_CLOSES)
                .right_aligned()
                .style(theme.muted()),
        );
    let inner = block.inner(popup).inner(Margin::new(1, 0));
    frame.render_widget(block, popup);
    let mut out = Lines::new(theme, usize::from(inner.width));
    for guide in view.blocks.iter().filter_map(|block| match block {
        Block::Guide { guide } => Some(*guide),
        _ => None,
    }) {
        if !out.lines.is_empty() {
            out.lines.push(Line::default());
        }
        out.guide(guide);
    }
    scroll.page = inner.height;
    scroll.max = u16::try_from(out.lines.len().saturating_sub(usize::from(inner.height)))
        .unwrap_or(u16::MAX);
    scroll.top = scroll.top.min(scroll.max);
    frame.render_widget(Paragraph::new(out.lines).scroll((scroll.top, 0)), inner);
}

fn popup_title(msg: Msg) -> String {
    let label = msg.text(LOCALE);
    let mut title = String::with_capacity(label.len() + 2);
    title.push(' ');
    title.push_str(label);
    title.push(' ');
    title
}

fn wrap_into(
    lines: &mut Vec<Line<'static>>,
    width: usize,
    text: &str,
    indent: usize,
    style: Style,
) {
    let room = width.saturating_sub(indent).max(1);
    lines.extend(wrap_lines(text, room).map(|chunk| {
        Line::from(vec![
            Span::raw(pad(indent)),
            Span::styled(chunk.to_owned(), style),
        ])
    }));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LabelColumn(usize);

impl Default for LabelColumn {
    fn default() -> Self {
        LabelColumn(LABEL_WIDTH)
    }
}

impl LabelColumn {
    pub(crate) fn fit<'a>(labels: impl IntoIterator<Item = &'a str>, width: usize) -> LabelColumn {
        let widest = labels.into_iter().map(UnicodeWidthStr::width).max();
        let wanted = widest.map_or(0, |widest| widest + NO_MARKER.width() + LABEL_GAP);
        LabelColumn(wanted.min(LABEL_MAX).min(width / 2).max(LABEL_WIDTH))
    }

    pub(crate) fn width(self) -> usize {
        self.0
    }

    pub(crate) fn gap(self, label: &str) -> &'static str {
        pad(self
            .0
            .saturating_sub(label.width() + NO_MARKER.width())
            .max(LABEL_GAP))
    }

    pub(crate) fn room(self, label: &str, width: usize) -> usize {
        let start = (label.width() + NO_MARKER.width() + LABEL_GAP).max(self.0);
        width.saturating_sub(start).max(1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Teaser {
    New,
    Joined,
}

pub(crate) struct Lines<'t> {
    theme: &'t Theme,
    width: usize,
    label: LabelColumn,
    pub(crate) lines: Vec<Line<'static>>,
    buf: String,
    teaser: Option<usize>,
}

impl<'t> Lines<'t> {
    pub(crate) fn new(theme: &'t Theme, width: usize) -> Self {
        Lines {
            theme,
            width,
            label: LabelColumn::default(),
            lines: Vec::new(),
            buf: String::new(),
            teaser: None,
        }
    }

    fn step(
        &mut self,
        view: &StepView,
        form: &mut Form,
        tables: &mut [TableView],
    ) -> Option<(usize, usize)> {
        let fields = form
            .rows()
            .iter()
            .filter(|row| form.is_visible(row))
            .map(|row| row.id.spec().label.text(LOCALE));
        let summaries = view.blocks.iter().flat_map(|block| match block {
            Block::Summary { rows } => rows.as_slice(),
            _ => &[],
        });
        let overrides = view.blocks.iter().flat_map(|block| match block {
            Block::Overrides { rows, .. } => rows.as_slice(),
            _ => &[],
        });
        self.label = LabelColumn::fit(
            fields
                .chain(summaries.map(|row| row.label.text(LOCALE)))
                .chain(overrides.map(|row| row.key.label().text(LOCALE))),
            self.width,
        );
        let top = self.lines.len();
        for found in view
            .issues
            .iter()
            .filter(|found| !shown_by_field(form, found))
        {
            self.issue(found, 0);
        }
        if self.lines.len() > top {
            self.lines.push(Line::default());
        }
        let mut focus_line = None;
        let mut rows = 0;
        let probes = view.blocks.windows(2).position(|pair| {
            matches!(pair, [Block::Checks { rows }, Block::Summary { .. }]
                if rows.first().is_some_and(|row| row.msg == Msg::DetectProbe))
        });
        for (index, block) in view.blocks.iter().enumerate() {
            if probes == Some(index) {
                continue;
            }
            match block {
                Block::Fields {
                    section,
                    advanced,
                    fields,
                } => {
                    let range = rows..rows + fields.len();
                    rows = range.end;
                    if *advanced && !form.shows_advanced() {
                        self.lines.push(Line::from(vec![
                            Span::styled(Msg::SectionAdvanced.text(LOCALE), self.theme.title()),
                            Span::styled(ADVANCED_KEY, self.theme.key),
                            Span::styled(ADVANCED_HIDDEN, self.theme.muted()),
                        ]));
                    } else {
                        self.heading(section.text(LOCALE));
                        let focus = form.focus();
                        for at in range {
                            let first = self.lines.len();
                            let focused = focus == Some(at);
                            if let Some(row) = form.row_mut(at) {
                                self.field(row, focused);
                            }
                            if focused {
                                focus_line = Some((first, self.lines.len().saturating_sub(1)));
                            }
                        }
                    }
                }
                Block::Table {
                    table, selection, ..
                } => match tables.iter_mut().find(|shown| shown.id() == *table) {
                    Some(shown) => {
                        self.heading(table.title().text(LOCALE));
                        self.table(shown, Some(selection.selected), &mut focus_line);
                    }
                    None => self.block(block),
                },
                Block::Guide { guide } => {
                    if self.teaser(*guide) == Teaser::Joined {
                        continue;
                    }
                }
                block => self.block(block),
            }
            if let Some(Block::Checks { rows }) = probes
                .filter(|at| at + 1 == index)
                .and_then(|at| view.blocks.get(at))
            {
                self.lines.push(Line::default());
                self.probe_log(rows);
            }
            self.lines.push(Line::default());
        }
        if lists_discovered(view)
            && let Some(shown) = tables
                .iter_mut()
                .find(|shown| shown.id() == TableId::Accounts)
        {
            self.heading(TableId::Accounts.title().text(LOCALE));
            self.table(shown, None, &mut focus_line);
        }
        if self.lines.last().is_some_and(|line| line.spans.is_empty()) {
            self.lines.pop();
        }
        focus_line
    }

    pub(crate) fn block(&mut self, block: &Block) {
        match block {
            Block::Fields { section, .. } => self.heading(section.text(LOCALE)),
            Block::Overrides { rows, .. } => {
                self.heading(Msg::UiOverrides.text(LOCALE));
                for row in rows {
                    self.override_row(row);
                }
            }
            Block::Table {
                table, selection, ..
            } => {
                self.heading(table.title().text(LOCALE));
                self.buf.clear();
                Msg::UiSelected.append(LOCALE, &[Arg::Count(selection.selected)], &mut self.buf);
                wrap_into(
                    &mut self.lines,
                    self.width,
                    &self.buf,
                    INDENT,
                    self.theme.text(),
                );
                self.muted(NEEDS_RUNNER, INDENT);
            }
            Block::Checks { rows } => {
                self.heading(Msg::UiChecks.text(LOCALE));
                for row in rows {
                    self.check(row);
                }
            }
            Block::Summary { rows } => {
                self.heading(Msg::UiSummary.text(LOCALE));
                for row in rows {
                    self.summary(row);
                }
            }
            Block::TypeCounts { rows } => self.type_counts(rows),
            Block::Notice { level, msg, args } => {
                self.notice(*level, *msg, args, 0);
            }
            Block::Actions { actions } => {
                self.heading(ACTIONS);
                self.actions(actions);
            }
            Block::Guide { guide } => {
                self.teaser(*guide);
            }
            Block::Downloads { items } => {
                self.heading(Msg::UiDownloads.text(LOCALE));
                for item in items {
                    self.download(item);
                }
            }
        }
    }

    fn teaser(&mut self, guide: GuideId) -> Teaser {
        let title = Span::styled(guide.title().text(LOCALE), self.theme.text());
        if let Some(line) = self.teaser.and_then(|at| self.lines.get_mut(at)) {
            line.push_span(Span::styled(GUIDE_JOIN, self.theme.muted()));
            line.push_span(title);
            return Teaser::Joined;
        }
        self.teaser = Some(self.lines.len());
        self.lines.push(Line::from(vec![
            Span::styled(GUIDE_KEY, self.theme.key),
            Span::styled(GUIDE_TEASER, self.theme.muted()),
            title,
        ]));
        Teaser::New
    }

    fn guide(&mut self, guide: GuideId) {
        self.buf.clear();
        guide.write_markdown(LOCALE, &mut self.buf);
        let mut lines = Vec::new();
        markdown::render(&self.buf, self.theme, self.width, &mut lines);
        for line in lines {
            self.wrapped_line(line);
        }
    }

    fn table(
        &mut self,
        view: &mut TableView,
        selected: Option<u64>,
        focus: &mut Option<(usize, usize)>,
    ) {
        let first = self.lines.len();
        if let Some(failure) = view.failure() {
            let style = Style::new().fg(self.theme.level(theme::Level::Error));
            wrap_into(&mut self.lines, self.width, failure, INDENT, style);
        }
        let room = self.width.saturating_sub(INDENT);
        let mut rows = Vec::with_capacity(usize::from(TABLE_ROWS) + 1);
        view.lines(self.theme, room, TABLE_ROWS, &mut rows);
        self.buf.clear();
        view.write_status(&mut self.buf, selected);
        wrap_into(
            &mut self.lines,
            self.width,
            &self.buf,
            INDENT,
            self.theme.muted(),
        );
        if let Some(line) = view.filter_line(self.theme, u16::try_from(room).unwrap_or(u16::MAX)) {
            self.indented(line);
        }
        for line in rows {
            self.indented(line);
        }
        if view.is_focused() {
            *focus = Some((first, self.lines.len().saturating_sub(1)));
        }
    }

    fn indented(&mut self, mut line: Line<'static>) {
        line.spans.insert(0, Span::raw(pad(INDENT)));
        self.lines.push(line);
    }

    pub(crate) fn problems_first(&mut self, rows: &[CheckRow]) {
        self.heading(Msg::UiChecks.text(LOCALE));
        let mut floor = 0;
        while let Some(least) = rows
            .iter()
            .map(|row| urgency(row.status))
            .filter(|&rank| rank >= floor)
            .min()
        {
            for row in rows.iter().filter(|row| urgency(row.status) == least) {
                self.check(row);
            }
            floor = least + 1;
        }
    }

    fn heading(&mut self, text: &'static str) {
        self.lines.push(Line::styled(text, self.theme.title()));
    }

    fn muted(&mut self, text: &str, indent: usize) {
        self.plain(text, indent, self.theme.muted());
    }

    fn plain(&mut self, text: &str, indent: usize, style: Style) {
        wrap_into(&mut self.lines, self.width, text, indent, style);
    }

    fn wrapped_line(&mut self, line: Line<'static>) {
        if line.width() <= self.width {
            self.lines.push(line);
            return;
        }
        let hanging = markdown::hanging(&line).min(self.width / 2);
        self.buf.clear();
        let mut runs = Vec::with_capacity(line.spans.len());
        for span in &line.spans {
            self.buf.push_str(&span.content);
            runs.push((self.buf.len(), span.style));
        }
        let text = self.buf.as_str();
        let mut rest = text;
        let mut room = self.width;
        loop {
            let (head, tail) = wrap_at(rest, room.max(1));
            let start = text.len() - rest.len();
            let end = start + head.len();
            let mut spans = Vec::with_capacity(runs.len() + 1);
            if room < self.width {
                spans.push(Span::raw(pad(hanging)));
            }
            let mut from = 0;
            for &(to, style) in &runs {
                if let Some(piece) = text.get(from.max(start)..to.min(end))
                    && !piece.is_empty()
                {
                    spans.push(Span::styled(piece.to_owned(), style));
                }
                from = to;
            }
            self.lines.push(Line::from(spans).style(line.style));
            if tail.is_empty() || tail.len() >= rest.len() {
                break;
            }
            rest = tail;
            room = self.width.saturating_sub(hanging);
        }
    }

    fn field(&mut self, row: &mut Row, focused: bool) {
        let theme = self.theme;
        let spec = row.id.spec();
        let label_style = if !row.enabled {
            theme.muted()
        } else if focused {
            theme.strong()
        } else {
            theme.title()
        };
        let label = spec.label.text(LOCALE);
        let mut spans = vec![
            Span::styled(if focused { MARKER } else { NO_MARKER }, theme.strong()),
            Span::styled(label, label_style),
            Span::raw(self.label.gap(label)),
        ];
        let room = self.label.room(label, self.width);
        let lead: usize = spans.iter().map(Span::width).sum();
        let value_style = if row.enabled {
            theme.text()
        } else {
            theme.muted()
        };
        let mut extra = Vec::new();
        match &mut row.editor {
            Editor::Text { input, .. } | Editor::Secret { input, .. } if focused => {
                let room = u16::try_from(room).unwrap_or(u16::MAX);
                spans.extend(owned(input.line(theme, room, true)).spans);
                if let Editor::Secret { input, set } = &row.editor
                    && input.is_empty()
                {
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(secret_label(*set).text(LOCALE), theme.muted()));
                    spans.push(Span::styled(SECRET_SYNTAX, theme.muted()));
                }
            }
            Editor::Lines { items, at, .. } if focused => {
                let room = u16::try_from(room).unwrap_or(u16::MAX);
                for (i, item) in items.iter_mut().enumerate() {
                    let line = owned(item.line(theme, room, i == *at));
                    if i == 0 {
                        spans.extend(line.spans);
                    } else {
                        let mut lead = vec![Span::raw(pad(self.label.width()))];
                        lead.extend(line.spans);
                        extra.push(Line::from(lead));
                    }
                }
            }
            Editor::Choice { choices, at, .. } if focused => {
                let (total, at) = (choices.len(), *at);
                let mut shown = String::new();
                row.editor.write_shown(&mut shown);
                spans.push(Span::styled(CHOICE_OPEN, theme.strong()));
                if shown.is_empty() {
                    spans.push(Span::styled(CHOICE_NONE, theme.muted()));
                } else {
                    spans.push(Span::styled(shown, theme.selected));
                }
                spans.push(Span::styled(CHOICE_CLOSE, theme.strong()));
                let mut count = String::new();
                match at {
                    Some(at) => {
                        let _ = write!(count, "  {} of {total}", at + 1);
                    }
                    None => {
                        let _ = write!(count, "  {total} choices");
                    }
                }
                spans.push(Span::styled(count, theme.muted()));
            }
            Editor::Bool { value, .. } if focused => {
                spans.push(Span::styled(
                    if *value { BOOL_ON } else { BOOL_OFF },
                    theme.selected,
                ));
            }
            editor => {
                self.buf.clear();
                editor.write_shown(&mut self.buf);
                let style = if matches!(editor, Editor::Secret { input, .. } if input.is_empty()) {
                    theme.muted()
                } else {
                    value_style
                };
                spans.push(Span::styled(clip(&self.buf, room), style));
            }
        }
        if let Origin::Detected { confidence, .. } = row.origin
            && !row.editor.is_dirty()
        {
            let mut shown = String::new();
            Msg::OriginDetected.append(LOCALE, &[Arg::Msg(Msg::from(confidence))], &mut shown);
            let used: usize = spans.iter().map(Span::width).sum();
            if used + BADGE_GAP.len() + shown.width() <= self.width {
                spans.push(Span::raw(BADGE_GAP));
                spans.push(Span::styled(shown, theme.muted()));
            } else {
                extra.push(Line::from(vec![
                    Span::raw(pad(lead)),
                    Span::styled(shown, theme.muted()),
                ]));
            }
        }
        self.lines.push(Line::from(spans));
        self.lines.extend(extra);
        if focused {
            self.muted(spec.help.text(LOCALE), INDENT);
        }
        if let Some(found) = row.shown_issue() {
            self.issue(found, INDENT);
        }
    }

    fn issue(&mut self, found: &Issue, indent: usize) {
        self.notice(found.level, found.msg, &found.args, indent);
    }

    fn notice(&mut self, level: Level, msg: Msg, args: &[Arg], indent: usize) {
        let level = theme::Level::from(level);
        let colour = self.theme.level(level);
        self.buf.clear();
        self.buf.push_str(level.icon());
        self.buf.push(' ');
        msg.append(LOCALE, args, &mut self.buf);
        wrap_into(
            &mut self.lines,
            self.width,
            &self.buf,
            indent,
            Style::new().fg(colour),
        );
    }

    fn check(&mut self, row: &CheckRow) {
        let (level, mark) = match row.status {
            CheckStatus::Pending => (theme::Level::Info, "…"),
            CheckStatus::Ok => (theme::Level::Ok, "✓"),
            CheckStatus::Absent => (theme::Level::Info, "-"),
            CheckStatus::Warn => (theme::Level::Warn, "!"),
            CheckStatus::Error => (theme::Level::Error, "✗"),
        };
        self.buf.clear();
        self.buf.push_str(mark);
        self.buf.push(' ');
        row.msg.append(LOCALE, &row.args, &mut self.buf);
        let style = Style::new().fg(self.theme.level(level));
        wrap_into(&mut self.lines, self.width, &self.buf, 2, style);
        if let Some(why) = &row.why {
            self.muted(why, INDENT + 2);
        }
    }

    fn probe_log(&mut self, rows: &[CheckRow]) {
        let found = rows
            .iter()
            .filter(|row| row.status == CheckStatus::Ok)
            .count();
        let count = |n: usize| Arg::Count(u64::try_from(n).unwrap_or(u64::MAX));
        let mut log = String::new();
        Msg::UiProbeLog.append(LOCALE, &[count(found), count(rows.len() - found)], &mut log);
        self.lines.push(Line::styled(log, self.theme.title()));
        for row in rows.iter().filter(|row| row.status == CheckStatus::Ok) {
            self.check(row);
        }
        for row in rows.iter().filter(|row| row.status != CheckStatus::Ok) {
            self.buf.clear();
            self.buf.push_str(NO_RESULT);
            row.msg.append(LOCALE, &row.args, &mut self.buf);
            wrap_into(
                &mut self.lines,
                self.width,
                &self.buf,
                2,
                self.theme.muted(),
            );
        }
    }

    fn summary(&mut self, row: &SummaryRow) {
        let label = row.label.text(LOCALE);
        self.buf.clear();
        let _ = row.value.write(LOCALE, &mut self.buf);
        self.lines.push(Line::from(vec![
            Span::raw(NO_MARKER),
            Span::styled(label, self.theme.title()),
            Span::raw(self.label.gap(label)),
            Span::styled(
                clip(&self.buf, self.label.room(label, self.width)),
                self.theme.text(),
            ),
        ]));
    }

    fn type_counts(&mut self, rows: &[TypeCountRow]) {
        self.heading(Msg::UiTypeCounts.text(LOCALE));
        if rows.is_empty() {
            self.muted(Msg::UiNothingCopied.text(LOCALE), INDENT);
            return;
        }
        let room = self.width.saturating_sub(INDENT);
        let mut widths = TypeCountRow::COLUMNS.map(|column| column.text(LOCALE).width());
        for row in rows {
            let [type_width, counts @ ..] = &mut widths;
            *type_width = (*type_width).max(row.ty.0.label().width());
            for (count, width) in row.counts().iter().zip(counts) {
                self.buf.clear();
                let _ = count.write(LOCALE, &mut self.buf);
                *width = (*width).max(self.buf.width());
            }
        }
        let [type_width, counts @ ..] = &mut widths;
        let numbers: usize = counts.iter().sum();
        let gap = if *type_width + numbers + COUNT_GAP * counts.len() <= room {
            COUNT_GAP
        } else {
            1
        };
        *type_width = (*type_width).min(room.saturating_sub(numbers + gap * counts.len()));
        let mut line = String::with_capacity(room + gap);
        for (column, width) in TypeCountRow::COLUMNS.iter().zip(widths) {
            count_cell(&mut line, column.text(LOCALE), width + gap);
        }
        self.indented(Line::styled(
            clip(line.trim_end(), room),
            self.theme.title(),
        ));
        let [type_width, counts @ ..] = widths;
        for row in rows {
            line.clear();
            count_cell(&mut line, row.ty.0.label(), type_width + gap);
            for (count, width) in row.counts().iter().zip(counts) {
                self.buf.clear();
                let _ = count.write(LOCALE, &mut self.buf);
                count_cell(&mut line, &self.buf, width + gap);
            }
            self.indented(Line::styled(clip(line.trim_end(), room), self.theme.text()));
        }
    }

    fn override_row(&mut self, row: &OverrideView) {
        let label = row.key.label().text(LOCALE);
        self.buf.clear();
        let _ = row.value.write_cli(row.key.kind(), &mut self.buf);
        let state = if row.overridden {
            Msg::UiOverridden
        } else {
            Msg::UiInherited
        };
        let style = if row.enabled {
            self.theme.text()
        } else {
            self.theme.muted()
        };
        self.lines.push(Line::from(vec![
            Span::raw(NO_MARKER),
            Span::styled(label, self.theme.title()),
            Span::raw(self.label.gap(label)),
            Span::styled(
                clip(
                    &self.buf,
                    self.label.room(label, self.width.saturating_sub(16)),
                ),
                style,
            ),
            Span::raw("  "),
            Span::styled(state.text(LOCALE), self.theme.muted()),
        ]));
        if let Some(reason) = row.reason {
            self.muted(reason.text(LOCALE), INDENT);
        }
    }

    fn actions(&mut self, actions: &[ActionView]) {
        let mut spans = vec![Span::raw(NO_MARKER)];
        for view in actions {
            let style = if view.enabled {
                self.theme.pill
            } else {
                self.theme.muted()
            };
            spans.push(Span::styled(" ", style));
            if let Some(key) = key_label(view.action) {
                spans.push(Span::styled("[", style));
                spans.push(Span::styled(key, style));
                spans.push(Span::styled("] ", style));
            }
            spans.push(Span::styled(view.action.label().text(LOCALE), style));
            spans.push(Span::styled(" ", style));
            spans.push(Span::raw(" "));
        }
        self.lines.push(Line::from(spans));
    }

    fn download(&mut self, item: &DownloadView) {
        let label = match item.target {
            DownloadTarget::File(kind) => kind.label(),
            DownloadTarget::Report(format) => format.label(),
        };
        let style = if item.enabled {
            self.theme.text()
        } else {
            self.theme.muted()
        };
        self.lines.push(Line::from(vec![
            Span::raw(NO_MARKER),
            Span::styled(label.text(LOCALE), style),
        ]));
        if let Some(reason) = item.reason {
            self.muted(reason.text(LOCALE), INDENT);
        }
    }
}

fn nav_block<'a>(mut block: Panel<'a>, nav: &Nav, theme: &Theme, width: u16) -> Panel<'a> {
    let back = nav.back.map(|step| step.title().text(LOCALE));
    let next = nav.next.map(|step| step.title().text(LOCALE));
    let needed = back.map_or(0, |title| {
        BACK_KEY.width() + BACK_ARROW.width() + title.width() + 1
    }) + next.map_or(0, |title| {
        1 + title.width() + NEXT_ARROW.width() + NEXT_KEY.width()
    });
    let titled = needed + NAV_GAP <= usize::from(width);
    if let Some(title) = back {
        let mut line = Line::from(vec![
            Span::styled(BACK_KEY, theme.key),
            Span::styled(BACK_ARROW, theme.muted()),
        ]);
        if titled {
            line.push_span(Span::styled(title, theme.muted()));
            line.push_span(Span::raw(" "));
        }
        block = block.title_bottom(line.left_aligned());
    }
    if let Some(title) = next {
        let mut line = Line::default();
        if titled {
            line.push_span(Span::raw(" "));
            line.push_span(Span::styled(title, theme.text()));
        }
        line.push_span(Span::styled(NEXT_ARROW, theme.muted()));
        line.push_span(Span::styled(NEXT_KEY, theme.key));
        block = block.title_bottom(line.right_aligned());
    }
    block
}

fn shown_by_field(form: &Form, found: &Issue) -> bool {
    found.field.is_some_and(|field| {
        form.rows()
            .iter()
            .any(|row| row.id == field && row.issue.as_ref() == Some(found) && form.is_visible(row))
    })
}

fn count_cell(line: &mut String, text: &str, width: usize) {
    let used = clip_into(line, text, width.saturating_sub(1));
    line.push_str(pad(width.saturating_sub(used)));
}

fn clip(text: &str, room: usize) -> String {
    let mut out = String::with_capacity(text.len() + '…'.len_utf8());
    clip_into(&mut out, text, room);
    out
}

fn owned(line: Line<'_>) -> Line<'static> {
    let style = line.style;
    Line::from(
        line.spans
            .into_iter()
            .map(|span| Span::styled(span.content.into_owned(), span.style))
            .collect::<Vec<_>>(),
    )
    .style(style)
}
