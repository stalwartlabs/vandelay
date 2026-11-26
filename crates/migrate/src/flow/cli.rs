/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};

use super::fields::{FieldId, StepDraft};
use super::id::{ActionId, StepId};
use super::value::{Kind, Value};

const PROGRAM: &str = "vandelay migrate";

impl StepId {
    pub const fn command(self) -> Option<&'static str> {
        match self {
            StepId::Start => Some("init"),
            StepId::Target => Some("target"),
            StepId::SourceDetect | StepId::SourceAccess => Some("source"),
            StepId::Accounts | StepId::Account => Some("select"),
            StepId::Data | StepId::Provisioning | StepId::Cutover => Some("options"),
            StepId::Preflight
            | StepId::Dashboard
            | StepId::AccountDetail
            | StepId::CutoverProxy
            | StepId::CutoverDomain
            | StepId::Verify => None,
        }
    }
}

impl Kind {
    pub const fn value_name(self) -> &'static str {
        match self {
            Kind::Text { .. } => "TEXT",
            Kind::Url(_) => "URL",
            Kind::HostPort => "HOST:PORT",
            Kind::Email => "ADDRESS",
            Kind::Secret => "SECRET",
            Kind::Bool => "BOOL",
            Kind::Choice(_) => "CHOICE",
            Kind::Number { .. } => "N",
            Kind::Duration { .. } => "DURATION",
            Kind::Size => "SIZE",
            Kind::Path => "PATH",
            Kind::Regexes => "REGEX",
            Kind::List { .. } => "LIST",
            Kind::Csv(_) => "FILE",
            Kind::Domains => "DOMAINS",
            Kind::Sha256 => "SHA256",
        }
    }
}

impl FieldId {
    pub fn write_cli_flag(self, out: &mut String) -> fmt::Result {
        let spec = self.spec();
        let Some(command) = spec.step.command() else {
            return Ok(());
        };
        write!(
            out,
            "{PROGRAM} --project=DIR {command} --{}={}",
            spec.flag,
            spec.kind.value_name()
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionTarget {
    Accounts,
    Domain,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionCli {
    pub command: &'static str,
    pub flag: Option<&'static str>,
}

impl fmt::Display for ActionCli {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.command)?;
        match self.flag {
            Some(flag) => write!(f, " --{flag}"),
            None => Ok(()),
        }
    }
}

impl ActionId {
    pub const fn target(self) -> ActionTarget {
        match self {
            ActionId::Discover
            | ActionId::Preflight
            | ActionId::Provision
            | ActionId::Stop
            | ActionId::Finish
            | ActionId::Pipeline => ActionTarget::Project,
            ActionId::DeltaSweep | ActionId::ConfirmMx => ActionTarget::Domain,
            _ => ActionTarget::Accounts,
        }
    }

    pub const fn cli(self) -> ActionCli {
        let (command, flag) = match self {
            ActionId::RetryFailed => ("run", Some("retry-failed")),
            ActionId::Rerun => ("run", Some("rerun")),
            ActionId::DeltaSweep => ("delta", Some("sweep")),
            ActionId::ConfirmMx => ("cutover-check", Some("confirm-mx")),
            ActionId::Pipeline => ("run", Some("plan")),
            action => (action.name(), None),
        };
        ActionCli { command, flag }
    }
}

impl StepDraft {
    pub fn write_cli(&self, out: &mut String) -> fmt::Result {
        let step = self.step();
        let Some(command) = step.command() else {
            return Ok(());
        };
        write!(out, "{PROGRAM} {command}")?;
        let defaults = self.defaults();
        let mut text = String::new();
        for spec in FieldId::of_step(step) {
            if !self.visible(spec.id) {
                continue;
            }
            let value = self.get(spec.id);
            if value == Value::Absent
                || defaults
                    .as_ref()
                    .is_some_and(|defaults| defaults.get(spec.id) == value)
            {
                continue;
            }
            match (&value, spec.kind) {
                (Value::Bool(true), Kind::Bool) => write!(out, " --{}", spec.flag)?,
                (Value::Bool(false), Kind::Bool) => write!(out, " --{}=false", spec.flag)?,
                (Value::List(items), _) => {
                    for item in items {
                        write!(out, " --{}=", spec.flag)?;
                        shell_quote(item, out);
                    }
                }
                (value, kind) => {
                    write!(out, " --{}=", spec.flag)?;
                    text.clear();
                    value.write_cli(kind, &mut text)?;
                    shell_quote(&text, out);
                }
            }
        }
        Ok(())
    }
}

fn shell_quote(text: &str, out: &mut String) {
    let plain = !text.is_empty()
        && text.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'_' | b'-'
                )
        });
    if plain {
        out.push_str(text);
        return;
    }
    out.push('\'');
    let mut parts = text.split('\'');
    if let Some(first) = parts.next() {
        out.push_str(first);
    }
    for part in parts {
        out.push_str("'\\''");
        out.push_str(part);
    }
    out.push('\'');
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/cli/tests.rs"]
mod tests;
