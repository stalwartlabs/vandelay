/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use axum::response::Html;
use maud::{Markup, html};
use url::form_urlencoded::Serializer;
use vandelay_migrate::flow::id::{StepId, TableId};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::table::{
    ColumnFilter, ColumnSpec, MAX_PAGE_SIZE, Page, PageRef, Row, Sort, SortDir, TableQuery,
};
use vandelay_migrate::flow::view::{Datum, Issue};
use vandelay_migrate::jobs::AccountId;

use super::block::actions::STEP_FIELD;
use super::block::summary::datum;
use super::block::{csrf, notice};
use super::icon::Icon;
use super::layout::{self, LIVE};
use super::prompt::DomId;
use super::{Ctx, RenderCtx};

pub const DEFAULT_SIZE: u16 = 50;
pub const MAX_FILTER: usize = 4 << 10;
pub const PICK: &str = "pick";
pub const PICK_MATCHING: &str = "matching";
pub const PICK_CLEAR: &str = "clear";
pub const PICK_CSV: &str = "csv";
pub const ROW_FIELD: &str = "id";
pub const WAS_FIELD: &str = "was";
pub const CSV_FIELD: &str = "csv";
const FILTER: &str = "filter";
const SORT: &str = "sort";
const DIR: &str = "dir";
const PAGE: &str = "page";
const SIZE: &str = "size";
const EMBED: &str = "embed";
const TRUE: &str = "true";
const FALSE: &str = "false";
pub const OUTER_AT_ONCE: &str = "outerHTML settle:0ms";
const LISTING_STATE: &str = "data-listing";
const RESYNC_SYNC: &str = "this:queue last";
const RESYNC_TRIGGER: &str = "sse:resync, sse:changed, sse:job";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Step,
    Page,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub table: TableId,
    pub step: Option<StepId>,
    pub filter: Box<str>,
    column: Option<u8>,
    dir: SortDir,
    pub page: u64,
    pub size: u16,
    pub host: Host,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub page: Page,
    pub selected: u64,
}

impl Listing {
    pub fn new(table: TableId, step: Option<StepId>, host: Host) -> Listing {
        Listing {
            table,
            step,
            filter: Box::default(),
            column: None,
            dir: SortDir::Asc,
            page: 1,
            size: DEFAULT_SIZE,
            host,
        }
    }

    pub fn set(&mut self, key: &str, value: &str) -> bool {
        hashify::fnc_map!(key.as_bytes(),
            "step" => {
                self.step = StepId::from_name(value.as_bytes());
                true
            },
            "filter" => {
                self.filter = value.trim().into();
                true
            },
            "sort" => {
                self.column = value
                    .parse::<u8>()
                    .ok()
                    .filter(|column| {
                        self.table
                            .columns()
                            .get(usize::from(*column))
                            .is_some_and(|spec| spec.sortable)
                    });
                true
            },
            "dir" => {
                self.dir = hashify::map!(value.as_bytes(), SortDir, "asc" => SortDir::Asc, "desc" => SortDir::Desc)
                    .copied()
                    .unwrap_or(SortDir::Asc);
                true
            },
            "page" => {
                self.page = value.parse::<u64>().map_or(1, |page| page.max(1));
                true
            },
            "size" => {
                self.size = value
                    .parse::<u16>()
                    .map_or(DEFAULT_SIZE, |size| size.clamp(1, MAX_PAGE_SIZE));
                true
            },
            "embed" => {
                self.host = match value == TRUE {
                    true => Host::Step,
                    false => Host::Page,
                };
                true
            },
            _ => false
        )
    }

    pub fn sort(&self) -> Option<Sort> {
        self.column.map(|column| Sort {
            column,
            dir: self.dir,
        })
    }

    pub const fn selectable(&self) -> bool {
        matches!(self.table, TableId::Accounts)
    }

    pub fn filterable(&self) -> bool {
        self.table
            .columns()
            .iter()
            .any(|spec| spec.filter != ColumnFilter::None)
    }

    pub fn drop_long_filter(&mut self) -> bool {
        let long = self.filter.len() > MAX_FILTER;
        if long {
            self.filter = Box::default();
        }
        long
    }

    pub fn query(&self) -> TableQuery {
        TableQuery {
            filter: (!self.filter.is_empty()).then(|| self.filter.clone()),
            sort: self.sort(),
            page: Some(PageRef {
                offset: (self.page - 1).saturating_mul(u64::from(self.size)),
                size: self.size,
            }),
        }
    }

    pub fn href(&self, project: &str) -> String {
        self.link(project, self.page, self.sort(), self.host)
    }

    fn link(&self, project: &str, page: u64, sort: Option<Sort>, host: Host) -> String {
        let mut out = String::with_capacity(64 + self.filter.len());
        let _ = write!(out, "/p/{project}/t/{}?", self.table.name());
        let start = out.len();
        let mut query = Serializer::for_suffix(out, start);
        self.each(page, sort, host, |key, value| {
            query.append_pair(key, value);
        });
        let mut out = query.finish();
        if out.ends_with('?') {
            out.pop();
        }
        out
    }

    pub fn fields(&self) -> Vec<(&'static str, String)> {
        let mut fields = Vec::with_capacity(7);
        self.each(self.page, self.sort(), self.host, |key, value| {
            fields.push((key, value.to_owned()));
        });
        fields
    }

    pub fn state(&self) -> Markup {
        html! {
            div hidden data-listing { (self.hidden()) }
        }
    }

    pub fn hidden(&self) -> Markup {
        html! {
            @for (key, value) in &self.fields() {
                input type="hidden" name=(*key) value=(value);
            }
        }
    }

    fn each(
        &self,
        page: u64,
        sort: Option<Sort>,
        host: Host,
        mut f: impl FnMut(&'static str, &str),
    ) {
        let mut number = String::with_capacity(20);
        if let Some(step) = self.step {
            f(STEP_FIELD, step.name());
        }
        if !self.filter.is_empty() {
            f(FILTER, &self.filter);
        }
        if let Some(sort) = sort {
            let _ = write!(number, "{}", sort.column);
            f(SORT, &number);
            f(DIR, dir_name(sort.dir));
        }
        if page > 1 {
            number.clear();
            let _ = write!(number, "{page}");
            f(PAGE, &number);
        }
        if self.size != DEFAULT_SIZE {
            number.clear();
            let _ = write!(number, "{}", self.size);
            f(SIZE, &number);
        }
        if host == Host::Step {
            f(EMBED, TRUE);
        }
    }

    fn pages(&self, total: u64) -> u64 {
        total.div_ceil(u64::from(self.size)).max(1)
    }

    const fn push(&self) -> &'static str {
        match self.host {
            Host::Page => TRUE,
            Host::Step => FALSE,
        }
    }

    pub fn tile_id(&self) -> String {
        let name = self.table.name();
        let mut id = String::with_capacity(5 + name.len());
        let _ = write!(id, "tile-{name}");
        id
    }

    pub fn target(&self) -> String {
        let name = self.table.name();
        let mut target = String::with_capacity(6 + name.len());
        let _ = write!(target, "#tile-{name}");
        target
    }
}

const fn dir_name(dir: SortDir) -> &'static str {
    match dir {
        SortDir::Asc => "asc",
        SortDir::Desc => "desc",
    }
}

const fn aria_sort(dir: SortDir) -> &'static str {
    match dir {
        SortDir::Asc => "ascending",
        SortDir::Desc => "descending",
    }
}

pub fn page(
    ctx: &Ctx<'_>,
    rc: &RenderCtx<'_>,
    listing: &Listing,
    loaded: Option<&Loaded>,
    notes: &[Issue],
) -> Html<String> {
    let title = rc.text(listing.table.title());
    let main = html! {
        h1 { (title) }
        @if let Some(step) = listing.step {
            p { a href=(rc.url(format_args!("s/{}", step.name()))) { (rc.text(Msg::UiBack)) } }
        }
        (tile(rc, listing, loaded, notes))
        (resync(rc, listing))
    };
    layout::page(ctx, title, main)
}

pub fn tile(
    rc: &RenderCtx<'_>,
    listing: &Listing,
    loaded: Option<&Loaded>,
    notes: &[Issue],
) -> Markup {
    let name = listing.table.name();
    let id = listing.tile_id();
    let target = listing.target();
    html! {
        section class="tile table-tile" id=(id) data-table=(name) {
            @for found in notes {
                (notice::render(rc, found.level, found.msg, &found.args))
            }
            @if listing.filterable() {
                (filter(rc, listing, &target))
            }
            @if let Some(loaded) = loaded {
                @if listing.selectable() {
                    @let action = rc.url(format_args!("t/{name}/selection"));
                    form id={ "sel-" (name) } class="selection-form" method="post" action=(action) autocomplete="off"
                        hx-post=(action) hx-trigger="change, submit" hx-target=(target) hx-swap=(OUTER_AT_ONCE) {
                        (csrf(rc))
                        (listing.hidden())
                        (rows(rc, listing, &loaded.page, &target))
                        (pager(rc, listing, loaded.page.total, &target))
                        (selection_bar(rc, listing, loaded.selected, loaded.page.total))
                    }
                    (csv(rc, listing, &target))
                } @else {
                    (rows(rc, listing, &loaded.page, &target))
                    (pager(rc, listing, loaded.page.total, &target))
                }
            }
            (listing.state())
        }
    }
}

pub fn resync(rc: &RenderCtx<'_>, listing: &Listing) -> Markup {
    let target = listing.target();
    html! {
        div hidden data-resync=(listing.tile_id()) hx-get=(rc.url(format_args!("t/{}", listing.table.name())))
            hx-include={ (target) " [" (LISTING_STATE) "]" }
            hx-trigger=(RESYNC_TRIGGER) hx-target=(target) hx-swap=(OUTER_AT_ONCE) hx-sync=(RESYNC_SYNC) {}
    }
}

pub fn swap(
    rc: &RenderCtx<'_>,
    listing: &Listing,
    loaded: Option<&Loaded>,
    notes: &[Issue],
) -> Markup {
    html! {
        (tile(rc, listing, loaded, notes))
        div hx-swap-oob={ "innerHTML:#" (LIVE) } {
            @for found in notes {
                p { (rc.msg(found.msg, &found.args)) }
            }
            @if let Some(loaded) = loaded.filter(|_| notes.is_empty()) {
                @if listing.selectable() {
                    p { (rc.msg(Msg::UiInMigration, &[Arg::Count(loaded.selected)])) }
                }
                p { (position(rc, listing, loaded.page.total)) }
            }
        }
    }
}

fn filter(rc: &RenderCtx<'_>, listing: &Listing, target: &str) -> Markup {
    let name = listing.table.name();
    let action = rc.url(format_args!("t/{name}"));
    let input = {
        let mut id = String::with_capacity(7 + name.len());
        let _ = write!(id, "filter-{name}");
        id
    };
    let mut kept = listing.clone();
    kept.filter = Box::default();
    kept.page = 1;
    html! {
        form id={ "find-" (name) } class="table-filter inline-form" method="get" action=(action) role="search"
            hx-get=(action) hx-target=(target) hx-swap=(OUTER_AT_ONCE) hx-push-url=(listing.push()) {
            (kept.hidden())
            label class="visually-hidden" for=(input) { (rc.text(Msg::UiFilter)) }
            span class="search-field" {
                (Icon::Search)
                input type="search" id=(input) name=(FILTER) value=(listing.filter) spellcheck="false" autocomplete="off";
            }
            button class="pill secondary" type="submit" { (rc.text(Msg::UiFilter)) }
        }
    }
}

fn rows(rc: &RenderCtx<'_>, listing: &Listing, page: &Page, target: &str) -> Markup {
    let name = listing.table.name();
    let selectable = listing.selectable();
    let columns = listing.table.columns();
    let span = columns.len() + usize::from(selectable);
    let sort = listing.sort();
    html! {
        div class="table-scroll" {
            table class="data-table" id={ "t-" (name) } {
                caption { span class="caption-line" { (Icon::Table) (rc.text(listing.table.title())) } }
                thead {
                    tr {
                        @if selectable {
                            th scope="col" class="select" {
                                span class="visually-hidden" { (rc.msg(Msg::UiSelectRow, &[Arg::Msg(listing.table.title())])) }
                            }
                        }
                        @for (index, column) in columns.iter().enumerate() {
                            @let current = sort.filter(|sort| usize::from(sort.column) == index);
                            @if column.sortable {
                                th scope="col" data-column=(column.name)
                                    aria-sort=(current.map_or("none", |sort| aria_sort(sort.dir))) {
                                    @let next = Sort {
                                        column: u8::try_from(index).unwrap_or(u8::MAX),
                                        dir: match current.map(|sort| sort.dir) {
                                            Some(SortDir::Asc) => SortDir::Desc,
                                            Some(SortDir::Desc) | None => SortDir::Asc,
                                        },
                                    };
                                    @let href = listing.link(rc.project, 1, Some(next), listing.host);
                                    a id={ "sort-" (name) "-" (column.name) } href=(href) hx-get=(href) hx-target=(target) hx-swap=(OUTER_AT_ONCE) hx-push-url=(listing.push()) {
                                        (rc.text(column.label))
                                    }
                                }
                            } @else {
                                th scope="col" data-column=(column.name) { (rc.text(column.label)) }
                            }
                        }
                    }
                }
                tbody id={ "t-" (name) "-rows" } {
                    @if page.rows.is_empty() {
                        tr { td class="empty" colspan=(span) { (rc.text(Msg::UiTableEmpty)) } }
                    }
                    @for (index, row) in page.rows.iter().enumerate() {
                        (row_markup(rc, listing, row, index == 0))
                    }
                }
            }
        }
    }
}

fn row_markup(rc: &RenderCtx<'_>, listing: &Listing, row: &Row, first: bool) -> Markup {
    let name = listing.table.name();
    let selectable = listing.selectable();
    let tabindex = match (selectable, first) {
        (true, _) => None,
        (false, true) => Some("0"),
        (false, false) => Some("-1"),
    };
    let class = (selectable && row.selected).then_some("selected");
    let progress = progress_column(listing.table).and_then(|at| {
        i64::try_from(row.id)
            .ok()
            .map(|id| (at, DomId::Progress(AccountId::new(id))))
    });
    html! {
        tr data-id=(row.id) class=[class] tabindex=[tabindex] {
            @if selectable {
                td class="select" {
                    input type="checkbox" id={ "sel-" (name) "-" (row.id) } name=(ROW_FIELD) value=(row.id)
                        checked[row.selected] aria-label=(rc.msg(Msg::UiSelectRow, &[Arg::Text(row_label(row))]));
                    @if row.selected {
                        input type="hidden" name=(WAS_FIELD) value=(row.id);
                    }
                }
            }
            @for (column, (cell, spec)) in row.cells.iter().zip(listing.table.columns()).enumerate() {
                @match progress.as_ref().filter(|(at, _)| *at == column) {
                    Some((_, event)) => {
                        td data-label=(rc.text(spec.label)) sse-swap=(event) hx-swap="innerHTML" hx-target="this" { (datum(rc, cell)) }
                    }
                    None => {
                        td data-label=(rc.text(spec.label)) {
                            @if account_column(listing.table) == Some(column) {
                                a href=(rc.url(format_args!("accounts/{}", row.id))) { (datum(rc, cell)) }
                            } @else if let (true, Datum::Msg { msg, args }) = (badged(spec), cell) {
                                span class={ "badge " (tone(*msg, args)) } { (datum(rc, cell)) }
                            } @else {
                                (datum(rc, cell))
                            }
                        }
                    }
                }
            }
        }
    }
}

fn badged(spec: &ColumnSpec) -> bool {
    hashify::set!(
        spec.name.as_bytes(),
        "state",
        "status",
        "verdict",
        "confidence"
    )
}

const fn tone(msg: Msg, args: &[Arg]) -> &'static str {
    match (msg, args) {
        (Msg::StateDisabledOnSource, [Arg::Msg(state)]) => state_tone(*state),
        (Msg::StateDisabledOnSource, _) => "warn",
        _ => state_tone(msg),
    }
}

const fn state_tone(msg: Msg) -> &'static str {
    match msg {
        Msg::StateReady
        | Msg::StateProvisioned
        | Msg::StateSynced
        | Msg::StateSwitched
        | Msg::StateVerified
        | Msg::StateCompleted
        | Msg::CheckOk
        | Msg::ChecklistReady
        | Msg::ConfidenceHigh => "ok",
        Msg::StateArchiving | Msg::StateCopying | Msg::StateSwitching | Msg::CheckPending => "busy",
        Msg::StateSkipped | Msg::CheckWarn | Msg::ConfidenceMedium | Msg::ConfidenceLow => "warn",
        Msg::CheckError => "error",
        _ => "plain",
    }
}

const fn account_column(table: TableId) -> Option<usize> {
    match table {
        TableId::Accounts | TableId::Dashboard | TableId::Switch | TableId::Verify => Some(0),
        TableId::DomainChecklist => Some(1),
        TableId::Domains
        | TableId::Lists
        | TableId::Conflicts
        | TableId::Detections
        | TableId::Preflight
        | TableId::Losses => None,
    }
}

const fn progress_column(table: TableId) -> Option<usize> {
    match table {
        TableId::Dashboard => Some(3),
        TableId::Accounts
        | TableId::Switch
        | TableId::Verify
        | TableId::DomainChecklist
        | TableId::Domains
        | TableId::Lists
        | TableId::Conflicts
        | TableId::Detections
        | TableId::Preflight
        | TableId::Losses => None,
    }
}

fn row_label(row: &Row) -> Box<str> {
    match row.cells.first() {
        Some(Datum::Text(text)) => text.clone(),
        _ => {
            let mut out = String::with_capacity(20);
            let _ = write!(out, "{}", row.id);
            out.into_boxed_str()
        }
    }
}

fn pager(rc: &RenderCtx<'_>, listing: &Listing, total: u64, target: &str) -> Markup {
    let name = listing.table.name();
    let pages = listing.pages(total);
    let page = listing.page;
    let position = position(rc, listing, total);
    html! {
        nav class="pager" aria-label=(position) {
            @if page > 1 {
                @let href = listing.link(rc.project, (page - 1).min(pages), listing.sort(), listing.host);
                a class="pill ghost" id={ "pager-" (name) "-prev" } rel="prev" href=(href) hx-get=(href) hx-target=(target) hx-swap=(OUTER_AT_ONCE) hx-push-url=(listing.push()) {
                    (rc.text(Msg::UiPagePrev))
                }
            } @else {
                span class="pill ghost" id={ "pager-" (name) "-prev" } role="link" tabindex="-1" aria-disabled="true" {
                    (rc.text(Msg::UiPagePrev))
                }
            }
            span class="position" { (position) }
            @if page < pages {
                @let href = listing.link(rc.project, page + 1, listing.sort(), listing.host);
                a class="pill ghost" id={ "pager-" (name) "-next" } rel="next" href=(href) hx-get=(href) hx-target=(target) hx-swap=(OUTER_AT_ONCE) hx-push-url=(listing.push()) {
                    (rc.text(Msg::UiPageNext))
                }
            } @else {
                span class="pill ghost" id={ "pager-" (name) "-next" } role="link" tabindex="-1" aria-disabled="true" {
                    (rc.text(Msg::UiPageNext))
                }
            }
        }
    }
}

fn position(rc: &RenderCtx<'_>, listing: &Listing, total: u64) -> String {
    let pages = listing.pages(total);
    rc.msg(
        Msg::UiPagePosition,
        &[Arg::Count(listing.page), Arg::Count(pages)],
    )
}

fn selection_bar(rc: &RenderCtx<'_>, listing: &Listing, selected: u64, matching: u64) -> Markup {
    let name = listing.table.name();
    html! {
        div class="selection-bar" {
            p class="selection" { (rc.msg(Msg::UiInMigration, &[Arg::Count(selected)])) }
            button class="pill secondary" id={ "save-" (name) } type="submit" { (rc.text(Msg::UiSaveSelection)) }
            @if matching > 0 {
                button class="pill secondary" id={ "pick-" (name) "-" (PICK_MATCHING) } type="submit" name=(PICK) value=(PICK_MATCHING) {
                    (rc.msg(Msg::UiSelectAllMatching, &[Arg::Count(matching)]))
                }
            }
            @if selected > 0 {
                button class="pill ghost" id={ "pick-" (name) "-" (PICK_CLEAR) } type="submit" name=(PICK) value=(PICK_CLEAR) {
                    (rc.text(Msg::UiClearSelection))
                }
            }
        }
    }
}

fn csv(rc: &RenderCtx<'_>, listing: &Listing, target: &str) -> Markup {
    let name = listing.table.name();
    let action = rc.url(format_args!("t/{name}/selection"));
    let input = {
        let mut id = String::with_capacity(4 + name.len());
        let _ = write!(id, "csv-{name}");
        id
    };
    html! {
        details class="selection-csv" {
            summary { (rc.text(Msg::UiSelectCsv)) }
            form id={ "pick-" (name) } class="stack-form" method="post" action=(action)
                hx-post=(action) hx-target=(target) hx-swap=(OUTER_AT_ONCE) {
                (csrf(rc))
                (listing.hidden())
                input type="hidden" name=(PICK) value=(PICK_CSV);
                div class="field-row" {
                    label for=(input) { (rc.text(Msg::UiSelectCsv)) }
                    textarea id=(input) class="mono" name=(CSV_FIELD) rows="6" spellcheck="false" autocomplete="off" required {}
                }
                button class="pill secondary" type="submit" { (rc.text(Msg::UiSave)) }
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/render/table/tests.rs"]
mod tests;
