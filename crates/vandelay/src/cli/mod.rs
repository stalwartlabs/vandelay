/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod auth;
mod dav;
mod ews;
mod export;
mod global;
mod graph;
mod imap;
mod inspect;
mod interrupt;
mod jmap;
mod maildir;
mod managesieve;
mod migrate;
mod report;
mod secret;
mod takeout;

use std::fmt;
use std::io::{self, IsTerminal};
use std::path::PathBuf;

use clap::{Command as ClapCommand, CommandFactory, FromArgMatches, Parser, Subcommand};
use regex::Regex;

use self::dav::DavImportArgs;
use self::ews::ExchangeEwsImportArgs;
use self::export::{ExportArgs, PrunePrompt};
use self::graph::ExchangeGraphImportArgs;
use self::imap::ImapImportArgs;
use self::inspect::InspectArgs;
use self::interrupt::{Interrupt, Target};
use self::jmap::JmapImportArgs;
use self::maildir::MaildirImportArgs;
use self::managesieve::ManageSieveImportArgs;
use self::migrate::{HELD_BY_RUNNER, Migrate, MigrateArgs, held_by_runner};
use self::report::{Report, RunKind};
use self::takeout::TakeoutImportArgs;
use crate::console::{ColorChoice, Console, Severity, Stream};
use vandelay_engine::error::{Error, ExitStatus};
use vandelay_engine::export::Export;
use vandelay_engine::import::Import;
use vandelay_engine::import::dav::DavKindArg;
use vandelay_engine::inspect::Inspect;
use vandelay_engine::logging::{Level, Logger, Sink};
use vandelay_engine::sync::{RunMode, RunOptions};

#[derive(Parser)]
#[command(
    name = "vandelay",
    version,
    about = "Vandelay: the JMAP importer-exporter"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,

    #[arg(
        long,
        global = true,
        value_enum,
        value_name = "WHEN",
        default_value = "auto",
        help = "Colour output: auto (terminal only, honours NO_COLOR), always or never"
    )]
    color: ColorChoice,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Read a source account into a local archive")]
    Import {
        #[command(subcommand)]
        source: Source,
    },
    #[command(about = "Push a local archive into a target JMAP server")]
    Export(Box<ExportArgs>),
    #[command(about = "Show the contents of a local archive (read-only)")]
    Inspect(Box<InspectArgs>),
    #[command(about = "Migrate a whole server or one account into Stalwart")]
    Migrate(Box<MigrateArgs>),
    #[cfg(feature = "tui")]
    #[command(about = "Interactive migration console")]
    Tui(Box<vandelay_tui::TuiArgs>),
    #[cfg(all(feature = "web", not(windows)))]
    #[command(about = "Serve the migration web UI")]
    Serve(Box<vandelay_web::ServeArgs>),
}

#[derive(Subcommand)]
enum Source {
    #[command(about = "JMAP server")]
    Jmap(Box<JmapImportArgs>),
    #[command(about = "IMAP server")]
    Imap(Box<ImapImportArgs>),
    #[command(about = "CalDAV server")]
    Caldav(Box<DavImportArgs>),
    #[command(about = "CardDAV server")]
    Carddav(Box<DavImportArgs>),
    #[command(about = "WebDAV server (plain files)")]
    Webdav(Box<DavImportArgs>),
    #[command(about = "ManageSieve server (Sieve scripts only)")]
    Managesieve(Box<ManageSieveImportArgs>),
    #[command(about = "Local Maildir++ tree")]
    Maildir(Box<MaildirImportArgs>),
    #[command(about = "Google Takeout (or any mbox/ics/vcf directory tree)")]
    Takeout(Box<TakeoutImportArgs>),
    #[command(about = "MS Exchange via EWS (SOAP/XML)", name = "exchange-ews")]
    ExchangeEws(Box<ExchangeEwsImportArgs>),
    #[command(
        about = "MS Exchange Online via Microsoft Graph",
        name = "exchange-graph"
    )]
    ExchangeGraph(Box<ExchangeGraphImportArgs>),
}

pub enum Action {
    Import(RunOptions, Import),
    Export(RunOptions, Export),
    Inspect(Inspect),
    Migrate(Migrate),
    #[cfg(feature = "tui")]
    Tui(vandelay_tui::Launch),
    #[cfg(all(feature = "web", not(windows)))]
    Serve(Box<vandelay_web::ServeArgs>),
}

impl Action {
    pub fn import(options: RunOptions, import: impl Into<Import>) -> Action {
        Action::Import(options, import.into())
    }

    pub fn with_console(self, console: Console) -> StyledAction {
        let sink = Sink::Stderr(console.err);
        let action = match self {
            Action::Import(mut options, import) => {
                options.logger = options.logger.with_sink(sink);
                Action::Import(options, import)
            }
            Action::Export(mut options, export) => {
                options.logger = options.logger.with_sink(sink);
                Action::Export(options, export)
            }
            Action::Inspect(mut inspect) => {
                inspect.request.styled = console.out;
                inspect.logger = inspect.logger.with_sink(sink);
                Action::Inspect(inspect)
            }
            Action::Migrate(migrate) => Action::Migrate(migrate),
            #[cfg(feature = "tui")]
            Action::Tui(launch) => Action::Tui(launch),
            #[cfg(all(feature = "web", not(windows)))]
            Action::Serve(args) => Action::Serve(args),
        };
        StyledAction { action, console }
    }

    pub fn fail(console: Console, err: &Error) -> ExitStatus {
        Action::report(console, err, err.exit_status())
    }

    fn report(console: Console, err: &dyn fmt::Display, status: ExitStatus) -> ExitStatus {
        eprintln!("{} {err}", console.err.severity(Severity::Error));
        status
    }
}

pub struct StyledAction {
    action: Action,
    console: Console,
}

impl StyledAction {
    pub fn run(self) -> ExitStatus {
        let StyledAction { action, console } = self;
        let (kind, options, outcome) = match action {
            Action::Import(options, import) => {
                Interrupt::install(Target::engine(&options));
                let run = RunHeader::start(&options, console);
                (RunKind::Import, run, import.run(options))
            }
            Action::Export(options, export) => {
                Interrupt::install(Target::engine(&options));
                let run = RunHeader::start(&options, console);
                let prompt = PrunePrompt {
                    confirm: export.confirm,
                    styled: console.err,
                };
                let kind = RunKind::Export(export.prune);
                let cancel = options.cancel.clone();
                (kind, run, prompt.settle(export.start(options), &cancel))
            }
            Action::Migrate(migrate) => return migrate.run(),
            #[cfg(feature = "tui")]
            Action::Tui(launch) => {
                return match vandelay_tui::run(launch) {
                    Ok(()) => ExitStatus::Ok,
                    Err(err) => Action::report(console, &err, err.exit_status()),
                };
            }
            #[cfg(all(feature = "web", not(windows)))]
            Action::Serve(args) => {
                return match vandelay_web::run(*args) {
                    Ok(()) => ExitStatus::Ok,
                    Err(err) => Action::report(console, &err, err.exit_status()),
                };
            }
            Action::Inspect(inspect) => {
                return match inspect.run(&mut io::stdout().lock()) {
                    Ok(()) => ExitStatus::Ok,
                    Err(err) if err.is_busy() && held_by_runner(&inspect.archive) => {
                        eprintln!("{} {HELD_BY_RUNNER}", console.err.severity(Severity::Error));
                        err.exit_status()
                    }
                    Err(err) => Action::fail(console, &err),
                };
            }
        };
        let RunHeader {
            logger,
            archive,
            mode,
        } = options;
        let report = Report {
            kind,
            archive: &archive,
            mode,
            summary: &outcome.summary,
        };
        let _ = report.write(console.out, &mut io::stdout().lock());
        match outcome.error {
            Some(err) => Action::fail(console, &err),
            None => report.status(&logger),
        }
    }
}

struct RunHeader {
    logger: Logger,
    archive: PathBuf,
    mode: RunMode,
}

impl RunHeader {
    fn start(options: &RunOptions, console: Console) -> RunHeader {
        let logger = options.logger.clone();
        if logger.enabled(Level::Default) && io::stderr().is_terminal() {
            eprintln!("{}\n", Stream::Stderr.logo().text(console.err));
        }
        RunHeader {
            logger,
            archive: options.archive.clone(),
            mode: options.mode,
        }
    }
}

impl Cli {
    pub fn try_parse_styled(choice: ColorChoice, console: Console) -> Result<Cli, clap::Error> {
        let logo = Stream::Stdout.logo().text(console.out);
        let matches = Cli::branded(Cli::command(), logo)
            .before_long_help(logo)
            .color(choice.clap())
            .try_get_matches()?;
        Cli::from_arg_matches(&matches)
    }

    fn branded(command: ClapCommand, logo: &'static str) -> ClapCommand {
        command
            .before_help(logo)
            .mut_subcommands(|sub| Cli::branded(sub, logo))
    }

    pub fn resolve(self) -> Result<Action, Error> {
        match self.command {
            Command::Import { source } => source.resolve(),
            Command::Export(args) => args.resolve(),
            Command::Inspect(args) => args.resolve(),
            Command::Migrate(args) => args.resolve(),
            #[cfg(feature = "tui")]
            Command::Tui(args) => {
                let colour = self.color.tui();
                Ok(Action::Tui(vandelay_tui::Launch::from_args(*args, colour)))
            }
            #[cfg(all(feature = "web", not(windows)))]
            Command::Serve(args) => Ok(Action::Serve(args)),
        }
    }
}

impl Source {
    fn resolve(self) -> Result<Action, Error> {
        match self {
            Source::Jmap(args) => args.resolve(),
            Source::Imap(args) => args.resolve(),
            Source::Caldav(args) => args.resolve(DavKindArg::Caldav),
            Source::Carddav(args) => args.resolve(DavKindArg::Carddav),
            Source::Webdav(args) => args.resolve(DavKindArg::Webdav),
            Source::Managesieve(args) => args.resolve(),
            Source::Maildir(args) => args.resolve(),
            Source::Takeout(args) => args.resolve(),
            Source::ExchangeEws(args) => args.resolve(),
            Source::ExchangeGraph(args) => args.resolve(),
        }
    }
}

#[derive(Clone, Copy)]
enum FolderFilter {
    Include,
    Exclude,
}

impl FolderFilter {
    fn flag(self) -> &'static str {
        match self {
            FolderFilter::Include => "--include",
            FolderFilter::Exclude => "--exclude",
        }
    }

    fn compile(self, raw: &[String]) -> Result<Vec<Regex>, Error> {
        raw.iter()
            .map(|r| {
                Regex::new(r)
                    .map_err(|e| Error::Usage(format!("{} {r:?}: invalid regex: {e}", self.flag())))
            })
            .collect()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/test_support.rs"]
pub(crate) mod test_support;

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/tests.rs"]
mod tests;
