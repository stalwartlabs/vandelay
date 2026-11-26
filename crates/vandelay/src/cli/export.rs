/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;

use clap::{ArgGroup, Args};

use super::Action;
use super::auth::{AccountFlags, AuthArgs};
use super::global::GlobalArgs;
use crate::console::{Column, Counted, Styled, Table, Tone};
use vandelay_engine::error::Error;
use vandelay_engine::export::{
    Confirm, Export, ExportMode, ExportOutcome, Prune, PrunePlan, UpdateMatched, VacationSelect,
};
use vandelay_engine::jmap::connect::ConnectConfig;
use vandelay_engine::sync::RunOutcome;
use vandelay_engine::sync::cancel::{CANCEL_POLL, Cancel};
use vandelay_engine::types::ObjectTypes;

const PRUNE_SAMPLE: usize = 5;
const PRUNE_COLUMNS: [Column; 3] = [
    Column::left("Type"),
    Column::right("Candidates"),
    Column::left("Sample"),
];

#[derive(Args)]
#[command(group(ArgGroup::new("account").required(true).args(["account_id", "account_name"])))]
pub(super) struct ExportArgs {
    #[arg(long, value_name = "URL", help = "Base URL or full JMAP session URL")]
    url: String,

    #[command(flatten)]
    auth: AuthArgs,

    #[arg(long, value_name = "ID", help = "Target account id")]
    account_id: Option<String>,

    #[arg(long, value_name = "NAME", help = "Target account name")]
    account_name: Option<String>,

    #[arg(
        long,
        value_name = "LIST",
        help = "Types to export, comma-separated and repeatable (default: all present in archive)"
    )]
    objects: Vec<String>,

    #[arg(long, help = "Delete target objects that match nothing in the archive")]
    prune: bool,

    #[arg(
        long,
        help = "Confirm --prune without asking (required when stdin is not a terminal)"
    )]
    yes: bool,

    #[arg(
        long,
        help = "Also bring flags and folders of emails already on the target in line with the archive, keeping those the archive never had"
    )]
    update_keywords: bool,

    #[command(flatten)]
    global: GlobalArgs,

    #[arg(value_name = "ARCHIVE", help = "Local SQLite archive")]
    archive: PathBuf,
}

impl ExportArgs {
    pub(super) fn resolve(self) -> Result<Action, Error> {
        let common = self.global.common_config(self.archive, Some(&self.url))?;
        let auth = self.auth.resolve()?;
        let account = AccountFlags {
            id: self.account_id,
            name: self.account_name,
        }
        .resolve()?;
        let objects = ObjectTypes::from_lists(&self.objects)?;

        Ok(Action::Export(
            common,
            Export {
                connect: ConnectConfig {
                    url: self.url,
                    auth,
                    account,
                },
                objects,
                prune: if self.prune {
                    Prune::Destroy
                } else {
                    Prune::Keep
                },
                confirm: if self.yes {
                    Confirm::Assume
                } else if io::stdin().is_terminal() {
                    Confirm::Ask
                } else {
                    Confirm::Unavailable
                },
                mode: ExportMode::Full {
                    update_matched: if self.update_keywords {
                        UpdateMatched::Keywords
                    } else {
                        UpdateMatched::Keep
                    },
                },
                vacation: VacationSelect::WithSieve,
            },
        ))
    }
}

#[derive(Clone, Copy)]
pub(super) struct PrunePrompt {
    pub confirm: Confirm,
    pub styled: Styled,
}

impl PrunePrompt {
    pub(super) fn settle(self, outcome: ExportOutcome, cancel: &Cancel) -> RunOutcome {
        let plan = match outcome {
            ExportOutcome::Done(outcome) => return outcome,
            ExportOutcome::PrunePending(plan) => plan,
        };
        let total = self.show(&plan);
        if plan.is_dry_run() {
            return plan.confirm();
        }
        match self.ask(total, cancel) {
            Ok(()) => plan.confirm(),
            Err(e) => plan.abandon(e),
        }
    }

    fn ask(self, total: Counted, cancel: &Cancel) -> Result<(), Error> {
        let (decided, decision) = mpsc::channel();
        thread::spawn(move || {
            let _ = decided.send(self.decide(total, &mut io::stdin().lock(), &mut io::stderr()));
        });
        loop {
            cancel.check()?;
            match decision.recv_timeout(CANCEL_POLL) {
                Ok(decision) => return decision,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Error::PruneAborted),
            }
        }
    }

    fn decide(
        &self,
        total: Counted,
        input: &mut impl BufRead,
        prompt: &mut impl Write,
    ) -> Result<(), Error> {
        match self.confirm {
            Confirm::Assume => Ok(()),
            Confirm::Unavailable => Err(Error::PruneUnconfirmed),
            Confirm::Ask => {
                let _ = write!(prompt, "Destroy {total} on the target? [y/N] ");
                let _ = prompt.flush();
                let mut line = String::new();
                input.read_line(&mut line).map_err(Error::partial)?;
                if hashify::set!(line.trim().as_bytes(), "y", "Y", "yes") {
                    Ok(())
                } else {
                    Err(Error::PruneAborted)
                }
            }
        }
    }

    fn show(&self, plan: &PrunePlan) -> Counted {
        let mut table = Table::new(&PRUNE_COLUMNS);
        let mut total = 0;
        for (ty, candidates) in plan.candidates() {
            total += candidates.len() as u64;
            table
                .cell(ty.label(), None)
                .count(candidates.len() as u64, Some(Tone::Bad))
                .cell(PruneSample(candidates), Some(Tone::Dim));
        }
        let total = Counted::new(total, "object", "objects");
        let mut err = io::stderr().lock();
        let _ = writeln!(
            err,
            "\n{}\n",
            self.styled.paint(
                Tone::Title,
                format_args!("Prune plan: {total} on the target with no match in the archive")
            )
        );
        let _ = table.write(self.styled, &mut err);
        total
    }
}

struct PruneSample<'p>(&'p [String]);

impl fmt::Display for PruneSample<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (n, id) in self.0.iter().take(PRUNE_SAMPLE).enumerate() {
            if n > 0 {
                f.write_str(", ")?;
            }
            f.write_str(id)?;
        }
        if self.0.len() > PRUNE_SAMPLE {
            f.write_str(", ...")?;
        }
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/export/tests.rs"]
mod tests;
