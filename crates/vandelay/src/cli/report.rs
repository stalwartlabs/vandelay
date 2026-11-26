/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::io::{self, Write};
use std::path::Path;

use crate::console::{Column, Counted, Grouped, Styled, Table, Tone};
use vandelay_engine::error::ExitStatus;
use vandelay_engine::export::Prune;
use vandelay_engine::logging::Logger;
use vandelay_engine::sync::{RunMode, Summary, TypeCounts};

const TOTAL: &str = "Total";
const IMPORT_PLAN_TITLE: &str = "Import plan (dry run, nothing written)";
const EXPORT_PLAN_TITLE: &str = "Export plan (dry run, nothing written)";
const IMPORT_COLUMNS: [Column; 7] = [
    Column::left("Type"),
    Column::right("Created"),
    Column::right("Fetched"),
    Column::right("Updated"),
    Column::right("Deleted"),
    Column::right("Skipped"),
    Column::right("Failed"),
];
const EXPORT_COLUMNS: [Column; 6] = [
    Column::left("Type"),
    Column::right("Created"),
    Column::right("Matched"),
    Column::right("Updated"),
    Column::right("Destroyed"),
    Column::right("Failed"),
];
const EXPORT_NOT_CREATED_COLUMNS: [Column; 7] = [
    Column::left("Type"),
    Column::right("Created"),
    Column::right("Matched"),
    Column::right("Refused"),
    Column::right("Updated"),
    Column::right("Destroyed"),
    Column::right("Failed"),
];
const NOT_COPIED_TITLE: &str = "Not copied";
const FAILURE_COLUMNS: [Column; 2] = [Column::left("Type"), Column::right("Failed")];
const IMPORT_PLAN_COLUMNS: [Column; 4] = [
    Column::left("Type"),
    Column::right("New"),
    Column::right("Vanished"),
    Column::right("Present"),
];
const EXPORT_PLAN_COLUMNS: [Column; 4] = [
    Column::left("Type"),
    Column::right("Create"),
    Column::right("Matched"),
    Column::right("Destroy"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunKind {
    Import,
    Export(Prune),
}

pub(super) struct Report<'a> {
    pub kind: RunKind,
    pub archive: &'a Path,
    pub mode: RunMode,
    pub summary: &'a Summary,
}

impl Report<'_> {
    pub(super) fn status(&self, logger: &Logger) -> ExitStatus {
        let failed = self.summary.failed();
        let refused = self.summary.refused().count() as u64;
        if failed > 0 {
            logger.error(format_args!(
                "{} failed; the archive is consistent and a re-run resumes",
                Counted::new(failed, "object", "objects")
            ));
            ExitStatus::Partial
        } else if refused > 0 {
            logger.error(format_args!(
                "{} refused by the target; see \"Not copied\" for what to change before a re-run",
                Counted::new(refused, "object was", "objects were")
            ));
            ExitStatus::Partial
        } else {
            ExitStatus::Ok
        }
    }

    pub(super) fn write(&self, styled: Styled, out: &mut dyn Write) -> io::Result<()> {
        self.write_plan(styled, out)?;
        self.write_counts(styled, out)?;
        self.write_not_copied(styled, out)
    }

    fn write_not_copied(&self, styled: Styled, out: &mut dyn Write) -> io::Result<()> {
        let notes = &self.summary.not_copied;
        if notes.is_empty() {
            return Ok(());
        }
        writeln!(out, "\n{}\n", styled.paint(Tone::Title, NOT_COPIED_TITLE))?;
        for note in notes {
            writeln!(out, "  - {}", note.detail)?;
        }
        Ok(())
    }

    fn write_plan(&self, styled: Styled, out: &mut dyn Write) -> io::Result<()> {
        let rows = &self.summary.plan;
        if rows.is_empty() {
            return Ok(());
        }
        let (title, columns) = match self.kind {
            RunKind::Import => (IMPORT_PLAN_TITLE, &IMPORT_PLAN_COLUMNS[..]),
            RunKind::Export(Prune::Destroy) => (EXPORT_PLAN_TITLE, &EXPORT_PLAN_COLUMNS[..]),
            RunKind::Export(Prune::Keep) => (
                EXPORT_PLAN_TITLE,
                &EXPORT_PLAN_COLUMNS[..EXPORT_PLAN_COLUMNS.len() - 1],
            ),
        };
        writeln!(out, "\n{}\n", styled.paint(Tone::Title, title))?;
        let mut table = Table::new(columns);
        for (ty, plan) in rows {
            table
                .cell(ty.label(), None)
                .count(plan.new, Some(Tone::Good));
            match self.kind {
                RunKind::Import => {
                    table
                        .count(plan.vanished, Some(Tone::Bad))
                        .count(plan.present, None);
                }
                RunKind::Export(prune) => {
                    table.count(plan.present, None);
                    if prune == Prune::Destroy {
                        table.count(plan.vanished, Some(Tone::Bad));
                    }
                }
            }
        }
        table.write(styled, out)
    }

    fn write_counts(&self, styled: Styled, out: &mut dyn Write) -> io::Result<()> {
        if self.mode == RunMode::DryRun {
            return self.write_failures(styled, out);
        }
        let rows = &self.summary.per_type;
        if rows.is_empty() {
            return Ok(());
        }
        writeln!(out, "\n{}\n", styled.paint(Tone::Title, Title(self)))?;
        let not_created = match self.kind {
            RunKind::Export(_) if self.summary.refused().next().is_some() => NotCreated::Shown,
            _ => NotCreated::Hidden,
        };
        let mut table = Table::new(match (self.kind, not_created) {
            (RunKind::Import, _) => &IMPORT_COLUMNS[..],
            (RunKind::Export(_), NotCreated::Hidden) => &EXPORT_COLUMNS[..],
            (RunKind::Export(_), NotCreated::Shown) => &EXPORT_NOT_CREATED_COLUMNS[..],
        });
        let mut total = TypeCounts::default();
        let mut total_not_created = 0;
        for (ty, counts) in rows {
            let refused = self.summary.refused().filter(|t| t == ty).count() as u64;
            table.cell(ty.label(), None);
            self.counts(&mut table, counts, not_created.with(refused), None);
            total.add(counts);
            total_not_created += refused;
        }
        if rows.len() > 1 {
            table.cell(TOTAL, Some(Tone::Heading));
            self.counts(
                &mut table,
                &total,
                not_created.with(total_not_created),
                Some(Tone::Heading),
            );
        }
        table.write(styled, out)?;
        self.write_retries(out)
    }

    fn write_failures(&self, styled: Styled, out: &mut dyn Write) -> io::Result<()> {
        let mut failed = self
            .summary
            .per_type
            .iter()
            .filter(|(_, counts)| counts.failed > 0)
            .peekable();
        if failed.peek().is_none() {
            return Ok(());
        }
        writeln!(out, "\n{}\n", styled.paint(Tone::Title, Title(self)))?;
        let mut table = Table::new(&FAILURE_COLUMNS);
        for (ty, counts) in failed {
            table
                .cell(ty.label(), None)
                .count(counts.failed, Some(Tone::Bad));
        }
        table.write(styled, out)?;
        self.write_retries(out)
    }

    fn write_retries(&self, out: &mut dyn Write) -> io::Result<()> {
        let summary = self.summary;
        if summary.retries_observed > 0 {
            writeln!(
                out,
                "\n  Retries: {} ({} honoured Retry-After)",
                Grouped(summary.retries_observed),
                Grouped(summary.retry_after_sleeps)
            )?;
        }
        Ok(())
    }

    fn counts(
        &self,
        table: &mut Table<'_>,
        counts: &TypeCounts,
        not_created: Option<u64>,
        tone: Option<Tone>,
    ) {
        match self.kind {
            RunKind::Import => table
                .count(counts.created, tone)
                .count(counts.fetched, tone)
                .count(counts.updated, tone)
                .count(counts.deleted, tone)
                .count(counts.skipped, tone),
            RunKind::Export(_) => {
                table.count(counts.created, tone);
                match not_created {
                    Some(refused) => table
                        .count(counts.skipped.saturating_sub(refused), tone)
                        .count(refused, Some(Tone::Bad)),
                    None => table.count(counts.skipped, tone),
                }
                .count(counts.updated, tone)
                .count(counts.deleted, tone)
            }
        }
        .count(counts.failed, Some(Tone::Bad));
    }
}

#[derive(Clone, Copy)]
enum NotCreated {
    Shown,
    Hidden,
}

impl NotCreated {
    fn with(self, count: u64) -> Option<u64> {
        match self {
            NotCreated::Shown => Some(count),
            NotCreated::Hidden => None,
        }
    }
}

struct Title<'r, 'a>(&'r Report<'a>);

impl fmt::Display for Title<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let report = self.0;
        let verb = match (report.kind, report.mode) {
            (RunKind::Import, RunMode::Apply) => "Imported into",
            (RunKind::Import, RunMode::DryRun) => "Dry run: import into",
            (RunKind::Export(_), RunMode::Apply) => "Exported from",
            (RunKind::Export(_), RunMode::DryRun) => "Dry run: export from",
        };
        write!(f, "{verb} {}", report.archive.display())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/report/tests.rs"]
mod tests;
