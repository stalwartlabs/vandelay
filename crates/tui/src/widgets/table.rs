/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::mem;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};
use time::UtcOffset;
use unicode_width::UnicodeWidthStr;
use vandelay_migrate::flow::id::TableId;
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::table::{Page, PageRef, Row, SelectBy, Sort, SortDir, TableQuery};
use vandelay_migrate::flow::view::Datum;

use crate::keymap::{Key, code, ctrl, key, keys, matches, resolve, upper};
use crate::text::LOCALE;
use crate::theme::Theme;
use crate::widgets::chrome::{clip_into, pad};
use crate::widgets::input::Input;

pub const PAGE_SIZE: u16 = 100;
pub const NEEDS_RUNNER: &str = "the table opens once a runner holds the project";
pub const LOADS_ON_FOCUS: &str = "tab to the list to unlock the project and load it";
const PAGE: u64 = PAGE_SIZE as u64;
const MAX_PAGES_KEPT: usize = 8;
const MAX_CELL_WIDTH: usize = 40;
const MIN_COLUMN_WIDTH: usize = 6;
const SPACING: &str = "  ";
const MARKED: &str = "● ";
const UNMARKED: &str = "  ";
const ASC: &str = " ▲";
const DESC: &str = " ▼";
const LOADING_ROW: &str = "…";
const LOADING: &str = "loading";
const NO_ROWS: &str = "no rows";
const SEPARATOR: &str = " · ";
const FILTER_LABEL: &str = "Filter ";
const SELECTED_FILTER: &str = "is:selected";
const BROWSE_HINT: &str = "tab: browse the rows";
const SELECT_HINT: &str = "tab: pick rows (space selects, A all, N none)";
const QUIT: &[Key] = &[ctrl('c')];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableAction {
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
    Filter,
    Sort,
    Select,
    SelectAll,
    SelectNone,
    Open,
}

keys! { pub KEYS, pub HINTS: TableAction;
    "↑ k" Up "previous row" - [code(KeyCode::Up), key('k')],
    "↓ j" Down "next row" - [code(KeyCode::Down), key('j')],
    "pgup" PageUp "page up" - [code(KeyCode::PageUp)],
    "pgdn" PageDown "page down" - [code(KeyCode::PageDown)],
    "home" First "first row" - [code(KeyCode::Home)],
    "G end" Last "last row" - [upper('G'), code(KeyCode::End)],
    "/" Filter "filter the rows" "filter" [key('/')],
    "s" Sort "sort by the next column" "sort" [key('s')],
    "space" Select "select or unselect the row" "select" [key(' ')],
    "A" SelectAll "select every matching row" "all" [upper('A')],
    "N" SelectNone "unselect every matching row" "none" [upper('N')],
    "enter" Open "open the account of an account or dashboard row, or show the whole row" "details" [code(KeyCode::Enter)],
}

pub fn takes(key: Key) -> bool {
    KEYS.iter().any(|binding| binding.takes(key))
}

pub fn browses(key: Key) -> bool {
    KEYS.iter()
        .any(|binding| binding.action != TableAction::Open && binding.takes(key))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterAction {
    Apply,
    Cancel,
}

keys! { pub FILTER_KEYS, pub FILTER_HINTS: FilterAction;
    "enter" Apply "apply the filter" "apply" [code(KeyCode::Enter)],
    "esc" Cancel "keep the previous filter" "cancel" [code(KeyCode::Esc)],
}

struct Loaded {
    number: u64,
    rows: Vec<Row>,
    fresh: bool,
}

#[derive(Default)]
struct Pager {
    pages: Vec<Loaded>,
    total: Option<u64>,
    current: bool,
    pending: Option<u64>,
}

impl Pager {
    fn row(&self, position: u64) -> Option<&Row> {
        let index = usize::try_from(position % PAGE).ok()?;
        self.pages
            .iter()
            .find(|loaded| loaded.number == position / PAGE)?
            .rows
            .get(index)
    }

    fn has_fresh(&self, number: u64) -> bool {
        self.pages
            .iter()
            .any(|loaded| loaded.number == number && loaded.fresh)
    }

    fn stale(&mut self) {
        self.pending = None;
        self.current = false;
        for loaded in &mut self.pages {
            loaded.fresh = false;
        }
    }

    fn store(&mut self, number: u64, rows: Vec<Row>, total: u64, focus: u64) {
        self.total = Some(total);
        self.current = true;
        let end = total.div_ceil(PAGE);
        self.pages
            .retain(|loaded| loaded.number != number && loaded.number < end);
        if !rows.is_empty() {
            self.pages.push(Loaded {
                number,
                rows,
                fresh: true,
            });
        }
        let focus = focus / PAGE;
        while self.pages.len() > MAX_PAGES_KEPT {
            let Some((far, _)) = self
                .pages
                .iter()
                .enumerate()
                .max_by_key(|(_, loaded)| loaded.number.abs_diff(focus))
            else {
                return;
            };
            self.pages.swap_remove(far);
        }
    }
}

pub struct TableView {
    id: TableId,
    filter: Option<Box<str>>,
    sort: Option<Sort>,
    editing: Option<Input>,
    pager: Pager,
    selected: u64,
    offset: u64,
    height: u16,
    widths: Box<[usize]>,
    focused: bool,
    failure: Option<Box<str>>,
    parked: bool,
    select: Option<SelectBy>,
    buf: String,
    marked: Marked,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Ask {
    #[default]
    Owed,
    Out,
    Settled,
}

#[derive(Clone, Copy, Debug, Default)]
enum Marked {
    #[default]
    Unshown,
    Counted {
        ask: Ask,
        count: Option<u64>,
        announce: bool,
    },
}

impl TableView {
    pub fn new(id: TableId) -> TableView {
        TableView {
            id,
            filter: None,
            sort: None,
            editing: None,
            pager: Pager::default(),
            selected: 0,
            offset: 0,
            height: 1,
            widths: header_widths(id),
            focused: false,
            failure: None,
            parked: false,
            select: None,
            buf: String::new(),
            marked: Marked::Unshown,
        }
    }

    pub fn counting_selection(id: TableId) -> TableView {
        TableView {
            marked: Marked::Counted {
                ask: Ask::Owed,
                count: None,
                announce: false,
            },
            ..TableView::new(id)
        }
    }

    pub fn announce_count(&mut self) {
        if let Marked::Counted { announce, .. } = &mut self.marked {
            *announce = true;
        }
    }

    pub fn marked(&self) -> Option<u64> {
        match self.marked {
            Marked::Counted { count, .. } => count,
            Marked::Unshown => None,
        }
    }

    pub fn next_count(&mut self) -> Option<TableQuery> {
        let Marked::Counted { ask, .. } = &mut self.marked else {
            return None;
        };
        if *ask != Ask::Owed || self.failure.is_some() || self.parked || self.pager.total.is_none()
        {
            return None;
        }
        *ask = Ask::Out;
        Some(TableQuery {
            filter: Some(SELECTED_FILTER.into()),
            sort: None,
            page: Some(PageRef { offset: 0, size: 1 }),
        })
    }

    pub fn counted(&mut self, total: Option<u64>) -> Option<u64> {
        let Marked::Counted {
            ask,
            count,
            announce,
        } = &mut self.marked
        else {
            return None;
        };
        *ask = Ask::Settled;
        if total.is_some() {
            *count = total;
        }
        let announced = mem::take(announce);
        total.filter(|_| announced)
    }

    pub fn id(&self) -> TableId {
        self.id
    }

    pub fn selectable(&self) -> bool {
        self.id == TableId::Accounts
    }

    pub fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
        self.parked &= !focused;
    }

    pub fn park(&mut self) {
        self.pager.pending = None;
        self.parked = !self.focused;
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn captures_text(&self) -> bool {
        self.editing.is_some()
    }

    pub fn total(&self) -> Option<u64> {
        self.pager.total
    }

    pub fn wanted_rows(&self) -> Option<u16> {
        let rows = match self.pager.total {
            Some(total) => u16::try_from(total).unwrap_or(u16::MAX).max(1),
            None if self.pager.pending.is_some() => return None,
            None => 1,
        };
        Some(
            rows.saturating_add(u16::from(self.failure.is_some()))
                .saturating_add(u16::from(self.editing.is_some())),
        )
    }

    pub fn filter(&self) -> Option<&str> {
        self.filter.as_deref()
    }

    pub fn sort(&self) -> Option<Sort> {
        self.sort
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn is_loading(&self) -> bool {
        self.pager.pending.is_some()
    }

    pub fn current(&self) -> Option<&Row> {
        self.pager.row(self.selected)
    }

    pub fn address_of(&self, by: &SelectBy) -> Option<&str> {
        let SelectBy::Ids { ids, .. } = by else {
            return None;
        };
        let row = self.current().filter(|row| **ids == [row.id])?;
        match row.cells.first() {
            Some(Datum::Text(address)) => Some(address),
            _ => None,
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(input) = &mut self.editing {
            input.paste(text);
        }
    }

    pub fn handle(&mut self, event: KeyEvent) -> bool {
        if let Some(input) = &mut self.editing {
            match resolve(FILTER_KEYS, event) {
                Some(FilterAction::Apply) => {
                    let typed = input.value().trim();
                    let filter = (!typed.is_empty()).then(|| Box::<str>::from(typed));
                    self.editing = None;
                    if filter != self.filter {
                        self.filter = filter;
                        self.reset();
                    }
                }
                Some(FilterAction::Cancel) => self.editing = None,
                None if matches(QUIT, event) => return false,
                None => {
                    input.handle(event);
                }
            }
            return true;
        }
        let Some(action) = resolve(KEYS, event) else {
            return false;
        };
        let page = u64::from(self.height.max(1));
        match action {
            TableAction::Open => return false,
            TableAction::Up => self.move_to(self.selected.saturating_sub(1)),
            TableAction::Down => self.move_to(self.selected.saturating_add(1)),
            TableAction::PageUp => self.move_to(self.selected.saturating_sub(page)),
            TableAction::PageDown => self.move_to(self.selected.saturating_add(page)),
            TableAction::First => self.move_to(0),
            TableAction::Last => self.move_to(u64::MAX),
            TableAction::Filter => {
                self.editing = Some(Input::new(self.filter.as_deref().unwrap_or_default()));
            }
            TableAction::Sort => {
                self.sort = next_sort(self.id, self.sort);
                self.reset();
            }
            TableAction::Select if !self.selectable() => return false,
            TableAction::Select => {
                if let Some(row) = self.current() {
                    self.select = Some(SelectBy::Ids {
                        ids: Box::new([row.id]),
                        selected: !row.selected,
                    });
                }
            }
            TableAction::SelectAll | TableAction::SelectNone if !self.selectable() => {
                return false;
            }
            TableAction::SelectAll | TableAction::SelectNone => {
                let selected = action == TableAction::SelectAll;
                if self.pager.total.is_some_and(|total| total > 0) {
                    self.select = Some(match &self.filter {
                        Some(filter) => SelectBy::Filter {
                            filter: filter.clone(),
                            selected,
                        },
                        None if selected => SelectBy::All,
                        None => SelectBy::None,
                    });
                }
            }
        }
        true
    }

    pub fn take_select(&mut self) -> Option<SelectBy> {
        self.select.take()
    }

    pub fn next_query(&mut self) -> Option<TableQuery> {
        if self.failure.is_some() || self.parked || self.pager.pending.is_some() {
            return None;
        }
        let first = self.offset / PAGE;
        let number = if self.pager.current {
            let total = self.pager.total.unwrap_or(0);
            let end = self
                .offset
                .saturating_add(u64::from(self.height.max(1)))
                .min(total);
            if end == 0 {
                return None;
            }
            (first..=(end - 1) / PAGE).find(|number| !self.pager.has_fresh(*number))?
        } else {
            first
        };
        self.pager.pending = Some(number);
        Some(TableQuery {
            filter: self.filter.clone(),
            sort: self.sort,
            page: Some(PageRef {
                offset: number.saturating_mul(PAGE),
                size: PAGE_SIZE,
            }),
        })
    }

    pub fn arrive(&mut self, page: Page) -> bool {
        let number = page.offset / PAGE;
        if page.table != self.id || self.pager.pending != Some(number) {
            return false;
        }
        self.pager.pending = None;
        let last = self.widths.len().saturating_sub(1);
        for row in &page.rows {
            for (index, (width, cell)) in self.widths.iter_mut().zip(&row.cells).enumerate() {
                self.buf.clear();
                let _ = cell.write(LOCALE, &mut self.buf);
                let measured = self.buf.width();
                *width = (*width).max(if index == last {
                    measured
                } else {
                    measured.min(MAX_CELL_WIDTH)
                });
            }
        }
        self.pager
            .store(number, page.rows, page.total, self.selected);
        self.move_to(self.selected);
        true
    }

    pub fn fail(&mut self, failure: impl Into<Box<str>>) {
        self.pager.pending = None;
        self.failure = Some(failure.into());
    }

    pub fn inherit(&mut self, old: &mut TableView) {
        self.filter = old.filter.take();
        self.sort = old.sort;
        self.editing = old.editing.take();
        self.pager = mem::take(&mut old.pager);
        self.pager.stale();
        self.selected = old.selected;
        self.offset = old.offset;
        self.height = old.height;
        self.widths = mem::take(&mut old.widths);
        self.parked = old.parked && !self.focused;
        if let (Marked::Counted { count, .. }, Marked::Counted { count: kept, .. }) =
            (&mut self.marked, old.marked)
        {
            *count = kept;
        }
    }

    fn reset(&mut self) {
        self.pager = Pager::default();
        self.selected = 0;
        self.offset = 0;
        self.failure = None;
        self.widths = header_widths(self.id);
    }

    fn move_to(&mut self, position: u64) {
        let Some(total) = self.pager.total else {
            return;
        };
        self.selected = position.min(total.saturating_sub(1));
        self.scroll_into_view();
    }

    fn scroll_into_view(&mut self) {
        let height = u64::from(self.height.max(1));
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset.saturating_add(height) {
            self.offset = self.selected + 1 - height;
        }
    }

    pub fn write_status(&self, out: &mut String, selected: Option<u64>) {
        let start = out.len();
        match (self.pager.total, &self.failure) {
            (_, Some(_)) => {}
            (Some(0), None) => {}
            (Some(total), None) => {
                let shown = total.min(self.offset.saturating_add(u64::from(self.height)));
                let _ = write!(out, "{}-{shown} of {total}", self.offset.saturating_add(1));
            }
            (None, None) if self.pager.pending.is_some() => out.push_str(LOADING),
            (None, None) if self.parked => out.push_str(LOADS_ON_FOCUS),
            (None, None) => out.push_str(NEEDS_RUNNER),
        }
        if let Some(filter) = &self.filter {
            separate(out, start);
            out.push_str(FILTER_LABEL);
            out.push_str(filter);
        }
        if let Some(sort) = self.sort
            && let Some(column) = self.id.columns().get(usize::from(sort.column))
        {
            separate(out, start);
            out.push_str(column.label.text(LOCALE));
            out.push(' ');
            let dir = match sort.dir {
                SortDir::Asc => Msg::UiSortAsc,
                SortDir::Desc => Msg::UiSortDesc,
            };
            out.push_str(dir.text(LOCALE));
        }
        if let Some(count) = selected.or(self.marked()).filter(|_| self.selectable()) {
            separate(out, start);
            Msg::UiSelected.append(LOCALE, &[Arg::Count(count)], out);
        }
        if !self.focused && self.pager.total.is_some_and(|total| total > 0) {
            separate(out, start);
            out.push_str(if self.selectable() {
                SELECT_HINT
            } else {
                BROWSE_HINT
            });
        }
    }

    pub fn filter_line(&mut self, theme: &Theme, width: u16) -> Option<Line<'static>> {
        let input = self.editing.as_mut()?;
        let room = width.saturating_sub(u16::try_from(FILTER_LABEL.width()).unwrap_or(0));
        let mut spans = vec![Span::styled(FILTER_LABEL, theme.title())];
        spans.extend(
            input
                .line(theme, room, true)
                .spans
                .into_iter()
                .map(|span| Span::styled(span.content.into_owned(), span.style)),
        );
        Some(Line::from(spans))
    }

    pub fn lines(
        &mut self,
        theme: &Theme,
        width: usize,
        height: u16,
        out: &mut Vec<Line<'static>>,
    ) {
        self.height = height.max(1);
        self.scroll_into_view();
        let columns = self.id.columns();
        let lead = if self.selectable() { MARKED.width() } else { 0 };
        let room = width
            .saturating_sub(lead)
            .saturating_sub(SPACING.len() * columns.len().saturating_sub(1));
        let cap = width_cap(&self.widths, room);
        let (key_width, cap) = match self.widths.split_first() {
            Some((key, rest)) if *key > cap && !rest.is_empty() => {
                let key = (*key).min(room / 2).max(cap);
                (key, width_cap(rest, room.saturating_sub(key)))
            }
            Some((key, _)) => ((*key).min(cap), cap),
            None => (0, cap),
        };
        let last = self.widths.len().saturating_sub(1);
        let shown = |index: usize, width: usize| match index {
            0 => key_width,
            _ => width.min(cap),
        };
        let others: usize = self
            .widths
            .iter()
            .take(last)
            .enumerate()
            .map(|(index, width)| shown(index, *width))
            .sum();
        let last_width = self.widths.last().map_or(0, |w| {
            (*w).min(room.saturating_sub(others)).max((*w).min(cap))
        });
        let shown = |index: usize, width: usize| {
            if index == last {
                last_width
            } else {
                shown(index, width)
            }
        };
        self.buf.clear();
        self.buf.push_str(pad(lead));
        for (index, (column, width)) in columns.iter().zip(&self.widths).enumerate() {
            if index > 0 {
                self.buf.push_str(SPACING);
            }
            let arrow = match self.sort {
                Some(sort) if usize::from(sort.column) == index => match sort.dir {
                    SortDir::Asc => ASC,
                    SortDir::Desc => DESC,
                },
                _ => "",
            };
            let label = column.label.text(LOCALE);
            let mut header = String::with_capacity(label.len() + arrow.len());
            header.push_str(label);
            header.push_str(arrow);
            push_cell(&mut self.buf, &header, shown(index, *width));
        }
        out.push(Line::styled(self.buf.trim_end().to_owned(), theme.title()));
        let Some(total) = self.pager.total else {
            return;
        };
        if total == 0 {
            out.push(Line::styled(NO_ROWS, theme.muted()));
            return;
        }
        let end = total.min(self.offset.saturating_add(u64::from(self.height)));
        for position in self.offset..end {
            let Some(row) = self.pager.row(position) else {
                out.push(Line::styled(LOADING_ROW, theme.muted()));
                continue;
            };
            let mut cells = String::with_capacity(width);
            for (index, (cell, width)) in row.cells.iter().zip(&self.widths).enumerate() {
                if index > 0 {
                    cells.push_str(SPACING);
                }
                let room = shown(index, *width);
                self.buf.clear();
                let _ = cell.write(LOCALE, &mut self.buf);
                if let Datum::Time(at) = cell
                    && self.buf.width() > room
                {
                    let at = at.to_offset(UtcOffset::UTC);
                    self.buf.clear();
                    let _ = write!(
                        self.buf,
                        "{:02}-{:02} {:02}:{:02}",
                        u8::from(at.month()),
                        at.day(),
                        at.hour(),
                        at.minute()
                    );
                }
                push_cell(&mut cells, &self.buf, room);
            }
            let used = cells.width() + lead;
            cells.push_str(pad(width.saturating_sub(used)));
            let style = if self.focused && position == self.selected {
                theme.selected
            } else {
                theme.text()
            };
            let mut spans = Vec::with_capacity(2);
            if lead > 0 {
                let mark = if row.selected { MARKED } else { UNMARKED };
                spans.push(Span::styled(mark, Style::new().fg(theme.accent)));
            }
            spans.push(Span::styled(cells, style));
            out.push(Line::from(spans));
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let body = area.height.saturating_sub(1);
        let mut lines = Vec::with_capacity(usize::from(area.height));
        self.lines(
            theme,
            usize::from(area.width.saturating_sub(1)),
            body,
            &mut lines,
        );
        frame.render_widget(Paragraph::new(lines), area);
        let Some(total) = self.pager.total.filter(|total| *total > u64::from(body)) else {
            return;
        };
        let mut bar = ScrollbarState::new(usize::try_from(total).unwrap_or(usize::MAX))
            .position(usize::try_from(self.selected).unwrap_or(usize::MAX))
            .viewport_content_length(usize::from(body));
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .thumb_symbol("┃")
                .style(Style::new().fg(theme.border))
                .thumb_style(Style::new().fg(theme.brand)),
            Rect {
                y: area.y.saturating_add(1),
                height: body,
                ..area
            },
            &mut bar,
        );
    }
}

fn separate(out: &mut String, start: usize) {
    if out.len() > start {
        out.push_str(SEPARATOR);
    }
}

fn header_widths(id: TableId) -> Box<[usize]> {
    id.columns()
        .iter()
        .map(|column| column.label.text(LOCALE).width() + ASC.width())
        .collect()
}

fn next_sort(id: TableId, sort: Option<Sort>) -> Option<Sort> {
    let mut sortable = id
        .columns()
        .iter()
        .enumerate()
        .filter(|(_, column)| column.sortable)
        .filter_map(|(index, _)| u8::try_from(index).ok());
    match sort {
        None => sortable.next().map(|column| Sort {
            column,
            dir: SortDir::Asc,
        }),
        Some(Sort {
            column,
            dir: SortDir::Asc,
        }) => Some(Sort {
            column,
            dir: SortDir::Desc,
        }),
        Some(Sort {
            column: current,
            dir: SortDir::Desc,
        }) => sortable
            .find(|column| *column > current)
            .map(|column| Sort {
                column,
                dir: SortDir::Asc,
            }),
    }
}

fn width_cap(widths: &[usize], room: usize) -> usize {
    let Some((last, rest)) = widths.split_last() else {
        return 0;
    };
    let last = (*last).min(MAX_CELL_WIDTH);
    let total = |cap: usize| -> usize {
        rest.iter().map(|width| (*width).min(cap)).sum::<usize>() + last.min(cap)
    };
    let widest = rest.iter().copied().max().unwrap_or(0).max(last);
    if total(widest) <= room {
        return widest;
    }
    let (mut low, mut high) = (MIN_COLUMN_WIDTH, widest);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if total(mid) <= room {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    low
}

fn push_cell(out: &mut String, text: &str, width: usize) {
    let used = clip_into(out, text, width);
    out.push_str(pad(width.saturating_sub(used)));
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/widgets/table/tests.rs"]
mod tests;
