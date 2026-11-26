/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;

use super::id::TableId;
use super::msg::{Arg, Args, Locale, Msg};
use super::view::Datum;
use crate::jobs::AccountId;
use crate::project::ProjectDir;
use crate::scheduler::{ChecklistRow, ChecklistStatus};
use crate::state::StateStore;
use crate::state::page::{self, PageError};

pub const MAX_PAGE_SIZE: u16 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnFilter {
    Text,
    Code,
    Count,
    Size,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnSpec {
    pub name: &'static str,
    pub label: Msg,
    pub sortable: bool,
    pub filter: ColumnFilter,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionSummary {
    pub selected: u64,
    pub matching: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sort {
    pub column: u8,
    pub dir: SortDir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRef {
    pub offset: u64,
    pub size: u16,
}

impl PageRef {
    pub fn clamped(self) -> PageRef {
        PageRef {
            offset: self.offset,
            size: self.size.clamp(1, MAX_PAGE_SIZE),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableQuery {
    pub filter: Option<Box<str>>,
    pub sort: Option<Sort>,
    pub page: Option<PageRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub id: u64,
    pub selected: bool,
    pub cells: Box<[Datum]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub table: TableId,
    pub total: u64,
    pub offset: u64,
    pub rows: Vec<Row>,
}

impl Page {
    pub fn read_accounts(project: &ProjectDir, query: &TableQuery) -> Result<Page, PageError> {
        let (conn, _) = StateStore::open_read_only(&project.state())?;
        page::accounts(&conn, query)
    }

    pub fn write_csv(&self, out: &mut String) {
        for (index, column) in self.table.columns().iter().enumerate() {
            csv_field(out, index, column.name);
        }
        out.push('\n');
        let mut cell = String::new();
        for row in &self.rows {
            for (index, datum) in row.cells.iter().enumerate() {
                cell.clear();
                datum.write_plain(&mut cell);
                csv_field(out, index, &cell);
            }
            out.push('\n');
        }
    }
}

impl Datum {
    fn write_plain(&self, out: &mut String) {
        let _ = match self {
            Datum::Text(text) => {
                out.push_str(text);
                Ok(())
            }
            Datum::Count(n) | Datum::Bytes(n) | Datum::Seconds(n) => write!(out, "{n}"),
            Datum::Time(at) => {
                if let Ok(text) = at.format(&Rfc3339) {
                    out.push_str(&text);
                }
                Ok(())
            }
            Datum::Msg { msg, args } => msg.write(Locale::En, args, out),
            Datum::Absent => Ok(()),
        };
    }
}

pub(crate) fn csv_field(out: &mut String, index: usize, field: &str) {
    if index > 0 {
        out.push(',');
    }
    if !field.starts_with('#') && !field.contains([',', '"', '\r', '\n']) {
        out.push_str(field);
        return;
    }
    out.push('"');
    for part in field.split_inclusive('"') {
        out.push_str(part);
        if part.ends_with('"') {
            out.push('"');
        }
    }
    out.push('"');
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum SelectBy {
    Ids { ids: Box<[u64]>, selected: bool },
    Filter { filter: Box<str>, selected: bool },
    All,
    None,
    Csv(Box<str>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum SelectionRef {
    Selection(TableId),
    Accounts(Box<[AccountId]>),
    Addresses(Box<[Box<str>]>),
    All,
}

macro_rules! columns {
    ($($name:literal => $label:ident, $sortable:literal, $filter:ident;)+) => {
        &[$(ColumnSpec {
            name: $name,
            label: Msg::$label,
            sortable: $sortable,
            filter: ColumnFilter::$filter,
        }),+]
    };
}

impl TableId {
    pub const fn columns(self) -> &'static [ColumnSpec] {
        match self {
            TableId::Accounts => columns! {
                "address" => ColAddress, true, Text;
                "name" => ColName, true, Text;
                "domain" => ColDomain, true, Text;
                "size" => ColSize, true, Size;
                "items" => ColItems, true, Count;
                "password" => ColPassword, true, Code;
                "logins" => ColLoginForms, false, Text;
                "conflict" => ColConflict, true, Code;
                "state" => ColState, true, Code;
            },
            TableId::Domains => columns! {
                "domain" => ColDomain, true, Text;
                "target" => ColTargetDomain, true, Text;
                "accounts" => ColAccounts, true, Count;
                "dkim" => ColDkim, false, Code;
                "state" => ColState, true, Code;
            },
            TableId::Lists => columns! {
                "address" => ColAddress, true, Text;
                "kind" => ColKind, true, Code;
                "members" => ColMembers, true, Count;
            },
            TableId::Conflicts => columns! {
                "kind" => ColKind, true, Code;
                "name" => ColName, true, Text;
                "reason" => ColReason, true, Code;
                "detail" => ColDetail, false, Text;
            },
            TableId::Detections => columns! {
                "probe" => ColProbe, false, Text;
                "result" => ColResult, false, Text;
                "confidence" => ColConfidence, false, Code;
            },
            TableId::Preflight => columns! {
                "check" => ColCheck, false, Code;
                "status" => ColStatus, true, Code;
                "accounts" => ColAccounts, true, Count;
                "detail" => ColDetail, false, Text;
            },
            TableId::Dashboard => columns! {
                "address" => ColAddress, true, Text;
                "state" => ColState, true, Code;
                "phase" => ColPhase, false, Code;
                "progress" => ColProgress, false, None;
                "last-delta" => ColLastDelta, true, None;
                "failure" => ColFailure, true, Code;
            },
            TableId::Switch => columns! {
                "address" => ColAddress, true, Text;
                "step" => ColStep, true, Code;
                "window" => ColWindow, true, None;
                "hold" => ColHold, true, Code;
                "decision" => ColDecision, true, Code;
            },
            TableId::DomainChecklist => columns! {
                "domain" => ColDomain, true, Text;
                "address" => ColAddress, true, Text;
                "last-delta" => ColLastDelta, true, None;
                "status" => ColStatus, true, Code;
            },
            TableId::Verify => columns! {
                "address" => ColAddress, true, Text;
                "verdict" => ColVerdict, true, Code;
                "detail" => ColDetail, false, Text;
            },
            TableId::Losses => columns! {
                "address" => ColAddress, true, Text;
                "kind" => ColKind, true, Code;
                "detail" => ColDetail, false, Text;
            },
        }
    }
}

impl From<ChecklistRow> for Row {
    fn from(row: ChecklistRow) -> Row {
        let (msg, args): (Msg, Args) = match row.status {
            ChecklistStatus::Ready => (Msg::ChecklistReady, Args::default()),
            ChecklistStatus::Stale => (Msg::ChecklistStale, Args::default()),
            ChecklistStatus::Blocking => (Msg::ChecklistBlocking, Args::default()),
            ChecklistStatus::Switched { by } => (Msg::ChecklistSwitched, Box::new([Arg::Text(by)])),
        };
        Row {
            id: row.account.get().cast_unsigned(),
            selected: false,
            cells: Box::new([
                Datum::Text(row.domain),
                Datum::Text(row.address),
                row.last_delta.map_or(Datum::Absent, Datum::Time),
                Datum::Msg { msg, args },
            ]),
        }
    }
}
