/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod action;
mod exec;
mod follow;
mod form;
mod render;

use std::fmt::Write;
use std::path::{Path, PathBuf, absolute};

use clap::error::ErrorKind;
use clap::{ArgMatches, Args, Command, FromArgMatches, Subcommand, ValueEnum};
use vandelay_engine::error::Error;
use vandelay_engine::types::ObjectType;
use vandelay_migrate::flow::api::{
    AccountRef, OverrideEdit, OverrideKey, Request, Side, UnlockSecret,
};
use vandelay_migrate::flow::fields::FieldId;
use vandelay_migrate::flow::id::{DownloadKind, GuideId, ReportFormat, StepId, TestId};
use vandelay_migrate::flow::table::PageRef;
use vandelay_migrate::flow::value::{FieldEdit, Kind, Value};
use vandelay_migrate::flow::wire::ObjectKey;
use vandelay_migrate::project::ProjectDir;
use vandelay_migrate::project::lock::ProjectLock;

use self::action::{ActionCall, Parsed};
pub(super) use self::exec::Migrate;
use self::form::{FormId, group_by_step};
use super::Action;

const DEFAULT_PAGE: u16 = 50;
const ENTRY_KEY: &str = "address";
const ARCHIVE_DEPTH: usize = 3;
pub(super) const HELD_BY_RUNNER: &str =
    "archive in use by the project runner; use `vandelay migrate inspect`";

pub(super) fn held_by_runner(archive: &Path) -> bool {
    let Ok(archive) = absolute(archive) else {
        return false;
    };
    archive
        .ancestors()
        .skip(1)
        .take(ARCHIVE_DEPTH)
        .map(ProjectDir::new)
        .find(|project| project.plan().is_file())
        .is_some_and(|project| ProjectLock::is_held(&project).unwrap_or(false))
}

#[derive(Args)]
pub(super) struct MigrateArgs {
    #[arg(
        long,
        global = true,
        value_name = "DIR",
        default_value = ".",
        help = "Project directory"
    )]
    project: PathBuf,

    #[arg(
        long,
        global = true,
        value_name = "FILE",
        help = "Unlock the secret store with this key file instead of a passphrase"
    )]
    key_file: Option<PathBuf>,

    #[command(subcommand)]
    command: MigrateCommand,
}

enum MigrateCommand {
    Form {
        form: FormId,
        edits: Vec<(StepId, FieldEdit)>,
    },
    Action(Parsed),
    Other(OtherCommand),
}

#[derive(Subcommand)]
enum OtherCommand {
    #[command(about = "Set plan keys by their plan.toml names")]
    Set {
        #[arg(value_name = "KEY=VALUE", required = true)]
        assignments: Vec<String>,
    },
    #[command(about = "Set per-account overrides")]
    AccountSet {
        #[arg(value_name = "ADDRESS")]
        address: String,
        #[arg(
            value_name = "KEY=VALUE",
            required = true,
            help = "Override keys; folder keys take one regex per value; repeat the key for more"
        )]
        assignments: Vec<String>,
    },
    #[command(
        about = "Detect the system behind a domain or an email address (optional; pre-selects unset fields)"
    )]
    Detect {
        #[arg(value_name = "DOMAIN_OR_ADDRESS")]
        input: String,
        #[arg(long, help = "Probe the Stalwart target instead of the source")]
        target: bool,
    },
    #[command(about = "Test access to the target, the proxy or the source")]
    Test {
        #[arg(value_name = "WHAT", value_parser = parse_test)]
        what: TestId,
    },
    #[command(about = "Show the project state")]
    Status {
        #[arg(long, help = "Print JSON")]
        json: bool,
    },
    #[command(about = "List the discovered accounts")]
    Inventory {
        #[arg(long, value_enum, default_value = "csv")]
        format: TableFormat,
    },
    #[command(about = "Write the migration report")]
    Report {
        #[arg(long, value_parser = parse_report, default_value = "json")]
        format: ReportFormat,
    },
    #[command(about = "Export the user list for an external identity provider")]
    ExportUsers {
        #[arg(long, value_enum, default_value = "csv")]
        format: UsersFormat,
        #[arg(
            long,
            value_name = "DN",
            help = "Base DN of the LDIF entries (required with --format ldif)"
        )]
        base_dn: Option<String>,
        #[arg(
            long,
            help = "Add each account's temporary password, written in clear text to the export file"
        )]
        include_temp_passwords: bool,
    },
    #[command(about = "Write the temporary passwords to a file encrypted with age")]
    ExportTempPasswords {
        #[arg(
            long,
            value_name = "PATH",
            help = "Read the encryption passphrase from this file instead of prompting"
        )]
        passphrase_file: Option<PathBuf>,
    },
    #[command(about = "Show the contents of an account's archive (read-only)")]
    Inspect {
        #[arg(
            long,
            value_name = "ADDRESS",
            help = "Address of the account, as `status` lists it"
        )]
        account: String,
        #[arg(
            value_name = "TYPE",
            value_parser = parse_object,
            help = "Object type to show, such as mailbox, email or sievescript (omit for a summary of all types)"
        )]
        target: Option<ObjectKey>,
        #[arg(
            long,
            value_name = "N",
            default_value_t = DEFAULT_PAGE,
            help = "Maximum rows to show"
        )]
        limit: u16,
        #[arg(
            long,
            value_name = "N",
            default_value_t = 0,
            help = "Skip the first N rows"
        )]
        offset: u64,
    },
    #[command(about = "Print a setup guide as Markdown")]
    Guide {
        #[arg(value_name = "NAME", value_parser = parse_guide)]
        guide: GuideId,
    },
    #[command(about = "Export the audit log")]
    Audit {
        #[arg(long, value_enum, default_value = "jsonl")]
        format: AuditFormat,
    },
    #[command(subcommand, about = "Unlock or wipe the secret store")]
    Secrets(SecretsCommand),
    #[command(subcommand, about = "Apply or discard hand edits of plan.toml")]
    Plan(PlanCommand),
    #[command(hide = true, about = "Serve the project as a detached runner")]
    Runner,
}

#[derive(Subcommand)]
enum SecretsCommand {
    #[command(about = "Unlock the secret store of a running project")]
    Unlock {
        #[arg(long, value_name = "FILE")]
        key_file: PathBuf,
    },
    #[command(about = "Overwrite and delete the secret store")]
    Wipe,
}

#[derive(Subcommand)]
enum PlanCommand {
    #[command(about = "Apply the edited plan.toml from the next task")]
    Reload,
    #[command(about = "Rewrite plan.toml from the runner's plan")]
    Discard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum TableFormat {
    Csv,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AuditFormat {
    Jsonl,
}

#[derive(Clone, Copy, ValueEnum)]
enum UsersFormat {
    Csv,
    Json,
    Ldif,
}

fn parse_test(raw: &str) -> Result<TestId, String> {
    parse_named(raw, TestId::from_name, TestId::ALL, TestId::name)
}

fn parse_guide(raw: &str) -> Result<GuideId, String> {
    parse_named(raw, GuideId::from_name, GuideId::ALL, GuideId::name)
}

fn parse_report(raw: &str) -> Result<ReportFormat, String> {
    parse_named(
        raw,
        ReportFormat::from_name,
        ReportFormat::ALL,
        ReportFormat::name,
    )
}

fn parse_object(raw: &str) -> Result<ObjectKey, String> {
    raw.parse::<ObjectType>()
        .map(ObjectKey)
        .map_err(|e| e.to_string())
}

fn parse_named<T: Copy>(
    raw: &str,
    from_name: fn(&[u8]) -> Option<T>,
    all: &[T],
    name: fn(T) -> &'static str,
) -> Result<T, String> {
    from_name(raw.as_bytes()).ok_or_else(|| {
        let mut out = String::from("expected one of ");
        for (i, &id) in all.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(name(id));
        }
        out
    })
}

impl FromArgMatches for MigrateCommand {
    fn from_arg_matches(matches: &ArgMatches) -> Result<MigrateCommand, clap::Error> {
        let Some((name, sub)) = matches.subcommand() else {
            return Err(clap::Error::new(ErrorKind::MissingSubcommand));
        };
        if let Some(form) = FormId::from_name(name) {
            return Ok(MigrateCommand::Form {
                form,
                edits: form.edits(sub),
            });
        }
        if action::is_command(name) {
            return action::parse(name, sub)
                .map(MigrateCommand::Action)
                .map_err(|text| {
                    clap::Error::raw(ErrorKind::ArgumentConflict, format!("{text}\n"))
                });
        }
        OtherCommand::from_arg_matches(matches).map(MigrateCommand::Other)
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = MigrateCommand::from_arg_matches(matches)?;
        Ok(())
    }
}

impl Subcommand for MigrateCommand {
    fn augment_subcommands(cmd: Command) -> Command {
        let cmd = FormId::ALL
            .iter()
            .fold(cmd, |cmd, form| cmd.subcommand(form.command()));
        let cmd = action::names().fold(cmd, |cmd, name| cmd.subcommand(action::command(name)));
        OtherCommand::augment_subcommands(cmd)
            .subcommand_required(true)
            .arg_required_else_help(true)
    }

    fn augment_subcommands_for_update(cmd: Command) -> Command {
        MigrateCommand::augment_subcommands(cmd)
    }

    fn has_subcommand(name: &str) -> bool {
        FormId::from_name(name).is_some()
            || action::is_command(name)
            || OtherCommand::has_subcommand(name)
    }
}

#[derive(Clone, Copy)]
struct Assignment<'a> {
    key: &'a str,
    raw: &'a str,
}

impl<'a> Assignment<'a> {
    fn split(text: &'a str) -> Result<Assignment<'a>, Error> {
        text.split_once('=')
            .map(|(key, raw)| Assignment {
                key: key.trim(),
                raw,
            })
            .ok_or_else(|| Error::Usage(format!("{text:?}: expected KEY=VALUE")))
    }

    fn value(self, kind: Kind) -> Result<Value, Error> {
        kind.parse(self.raw)
            .map_err(|e| Error::Usage(format!("{}: {e}", self.key)))
    }

    fn repeat(self, stored: &mut Value, next: Value, kind: Kind) -> Result<(), Error> {
        let key = self.key;
        if !kind.is_list() {
            return Err(Error::Usage(format!("{key} is given more than once")));
        }
        if stored.join_list(next) {
            Ok(())
        } else {
            Err(Error::Usage(format!(
                "{key}= with an empty value clears the list and cannot be combined with other {key} values"
            )))
        }
    }

    fn fields(texts: &[String]) -> Result<Vec<(StepId, FieldEdit)>, Error> {
        let mut edits: Vec<(StepId, FieldEdit)> = Vec::with_capacity(texts.len());
        for text in texts {
            let assignment = Assignment::split(text)?;
            let key = assignment.key;
            let field = FieldId::from_key(key.as_bytes())
                .ok_or_else(|| Error::Usage(format!("unknown plan key {key}")))?;
            let spec = field.spec();
            let value = assignment.value(spec.kind)?;
            match edits.iter_mut().find(|(_, edit)| edit.field == field) {
                Some((_, edit)) => assignment.repeat(&mut edit.value, value, spec.kind)?,
                None => edits.push((spec.step, FieldEdit { field, value })),
            }
        }
        Ok(edits)
    }

    fn overrides(texts: &[String]) -> Result<Vec<OverrideEdit>, Error> {
        let mut edits: Vec<OverrideEdit> = Vec::with_capacity(texts.len());
        for text in texts {
            let assignment = Assignment::split(text)?;
            let key = OverrideKey::from_name(assignment.key.as_bytes())
                .ok_or_else(|| assignment.unknown_override())?;
            let value = assignment.value(key.kind())?;
            match edits.iter_mut().find(|edit| edit.key == key) {
                Some(edit) => assignment.repeat(&mut edit.value, value, key.kind())?,
                None => edits.push(OverrideEdit { key, value }),
            }
        }
        Ok(edits)
    }

    #[cold]
    fn unknown_override(self) -> Error {
        let name = self.key;
        if name == ENTRY_KEY {
            return Error::Usage(format!(
                "{ENTRY_KEY} is the first argument of account-set; use {}= to set the target address",
                OverrideKey::Target.name()
            ));
        }
        let mut text = format!("unknown account key {name}; valid keys:");
        for key in OverrideKey::ALL {
            let _ = write!(text, " {}", key.name());
        }
        Error::Usage(text)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Listing {
    Inventory(TableFormat),
    Checklist { domain: Option<Box<str>> },
}

#[derive(Debug)]
enum Invocation {
    Edits {
        form: Option<FormId>,
        edits: Vec<(StepId, Vec<FieldEdit>)>,
    },
    Runner(ActionCall),
    Opened(Request),
    Detect {
        input: String,
        side: Side,
    },
    Status {
        json: bool,
    },
    Audit(AuditFormat),
    Listing(Listing),
    Guide(GuideId),
    WipeSecrets,
    TempPasswords {
        passphrase_file: Option<PathBuf>,
    },
    Serve,
}

impl MigrateCommand {
    fn invocation(self) -> Result<Invocation, Error> {
        Ok(match self {
            MigrateCommand::Form { form, edits } => Invocation::Edits {
                form: Some(form),
                edits: group_by_step(edits),
            },
            MigrateCommand::Action(Parsed::Action(call)) => Invocation::Runner(call),
            MigrateCommand::Action(Parsed::Checklist { domain }) => {
                Invocation::Listing(Listing::Checklist { domain })
            }
            MigrateCommand::Other(command) => command.invocation()?,
        })
    }
}

impl OtherCommand {
    fn invocation(self) -> Result<Invocation, Error> {
        let request = match self {
            OtherCommand::Set { assignments } => {
                return Ok(Invocation::Edits {
                    form: None,
                    edits: group_by_step(Assignment::fields(&assignments)?),
                });
            }
            OtherCommand::AccountSet {
                address,
                assignments,
            } => {
                return Ok(Invocation::Opened(Request::Override {
                    account: AccountRef::Address(address.into_boxed_str()),
                    edits: Assignment::overrides(&assignments)?,
                }));
            }
            OtherCommand::Detect { input, target } => {
                return Ok(Invocation::Detect {
                    input,
                    side: if target { Side::Target } else { Side::Source },
                });
            }
            OtherCommand::Test { what } => Request::Test { what },
            OtherCommand::Status { json } => return Ok(Invocation::Status { json }),
            OtherCommand::Inventory { format } => {
                return Ok(Invocation::Listing(Listing::Inventory(format)));
            }
            OtherCommand::Audit { format } => return Ok(Invocation::Audit(format)),
            OtherCommand::Guide { guide } => return Ok(Invocation::Guide(guide)),
            OtherCommand::Report { format } => Request::Report { format },
            OtherCommand::ExportUsers {
                format,
                base_dn,
                include_temp_passwords,
            } => Request::Download {
                kind: match format {
                    UsersFormat::Csv => DownloadKind::UsersCsv,
                    UsersFormat::Json => DownloadKind::UsersJson,
                    UsersFormat::Ldif => DownloadKind::UsersLdif,
                },
                base_dn: base_dn.map(String::into_boxed_str),
                temp_passwords: include_temp_passwords,
                passphrase: None,
            },
            OtherCommand::ExportTempPasswords { passphrase_file } => {
                return Ok(Invocation::TempPasswords { passphrase_file });
            }
            OtherCommand::Inspect {
                account,
                target,
                limit,
                offset,
            } => Request::Inspect {
                account: AccountRef::Address(account.into_boxed_str()),
                target,
                page: PageRef {
                    offset,
                    size: limit,
                },
            },
            OtherCommand::Secrets(SecretsCommand::Unlock { key_file }) => Request::Unlock {
                secret: UnlockSecret::KeyFile(key_file),
            },
            OtherCommand::Secrets(SecretsCommand::Wipe) => return Ok(Invocation::WipeSecrets),
            OtherCommand::Plan(PlanCommand::Reload) => Request::ReloadPlan,
            OtherCommand::Plan(PlanCommand::Discard) => Request::DiscardPlanChanges,
            OtherCommand::Runner => return Ok(Invocation::Serve),
        };
        Ok(Invocation::Runner(ActionCall::request(request)))
    }
}

impl MigrateArgs {
    pub(super) fn resolve(self) -> Result<Action, Error> {
        Ok(Action::Migrate(Migrate {
            project: self.project,
            key_file: self.key_file,
            invocation: self.command.invocation()?,
        }))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/vandelay/src/cli/migrate/tests.rs"]
mod tests;
