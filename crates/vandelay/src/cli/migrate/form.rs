/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ffi::OsStr;

use clap::builder::{PossibleValue, TypedValueParser};
use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgMatches, Command};
use vandelay_migrate::flow::fields::{FIELDS, FieldSpec};
use vandelay_migrate::flow::id::StepId;
use vandelay_migrate::flow::msg::Locale;
use vandelay_migrate::flow::value::{FieldEdit, Kind, Value};

const ADVANCED: &str = "Advanced";

macro_rules! forms {
    ($($variant:ident => $name:literal, $about:literal;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(super) enum FormId {
            $($variant),+
        }

        impl FormId {
            pub(super) const ALL: &'static [FormId] = &[$(FormId::$variant),+];

            pub(super) const fn name(self) -> &'static str {
                match self {
                    $(FormId::$variant => $name),+
                }
            }

            pub(super) fn from_name(name: &str) -> Option<FormId> {
                hashify::map!(name.as_bytes(), FormId, $($name => FormId::$variant),+).copied()
            }

            const fn about(self) -> &'static str {
                match self {
                    $(FormId::$variant => $about),+
                }
            }
        }
    };
}

forms! {
    Init => "init", "Create a migration project";
    Target => "target", "Set the Stalwart target";
    Source => "source", "Set the source system and its access";
    Select => "select", "Choose the accounts to migrate";
    Options => "options", "Set data, provisioning and cutover options";
}

impl FormId {
    pub(super) fn steps(self) -> impl Iterator<Item = StepId> {
        StepId::ALL
            .iter()
            .copied()
            .filter(move |step| step.command() == Some(self.name()))
    }

    pub(super) fn fields(self) -> impl Iterator<Item = &'static FieldSpec> {
        FIELDS
            .iter()
            .filter(move |spec| spec.step.command() == Some(self.name()))
    }

    pub(super) fn command(self) -> Command {
        self.fields().fold(
            Command::new(self.name()).about(self.about()),
            |command, spec| command.arg(FormId::field_arg(spec)),
        )
    }

    fn field_arg(spec: &'static FieldSpec) -> Arg {
        let parser = KindParser(spec.kind);
        let arg = Arg::new(spec.key)
            .long(spec.flag)
            .value_name(spec.kind.value_name())
            .help(spec.help.text(Locale::En))
            .value_parser(parser);
        let arg = match spec.kind {
            Kind::Bool => arg
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("true"),
            kind if kind.is_list() => arg.action(ArgAction::Append),
            _ => arg,
        };
        if spec.advanced {
            arg.help_heading(ADVANCED)
        } else {
            arg
        }
    }

    pub(super) fn edits(self, matches: &ArgMatches) -> Vec<(StepId, FieldEdit)> {
        self.fields()
            .filter_map(|spec| {
                let mut values = matches.get_many::<Value>(spec.key)?;
                let first = values.next()?.clone();
                let value = values.fold(first, merge_lists);
                Some((
                    spec.step,
                    FieldEdit {
                        field: spec.id,
                        value,
                    },
                ))
            })
            .collect()
    }
}

fn merge_lists(mut acc: Value, next: &Value) -> Value {
    if let Value::Absent = acc {
        return next.clone();
    }
    acc.join_list(next.clone());
    acc
}

#[derive(Clone, Copy)]
pub(super) struct KindParser(pub(super) Kind);

impl TypedValueParser for KindParser {
    type Value = Value;

    fn parse_ref(
        &self,
        cmd: &Command,
        arg: Option<&Arg>,
        value: &OsStr,
    ) -> Result<Value, clap::Error> {
        let invalid = |text: String| {
            clap::Error::raw(ErrorKind::ValueValidation, text).format(&mut cmd.clone())
        };
        let flag = arg.and_then(Arg::get_long).unwrap_or_default();
        let raw = value
            .to_str()
            .ok_or_else(|| invalid(format!("--{flag}: the value is not valid UTF-8\n")))?;
        let parsed = match self.0 {
            Kind::Regexes => self.0.parse_list([raw].into_iter()),
            kind => kind.parse(raw),
        };
        parsed.map_err(|e| match self.0 {
            Kind::Secret => invalid(format!("--{flag}: {e}\n")),
            _ => invalid(format!("--{flag} {raw:?}: {e}\n")),
        })
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        match self.0 {
            Kind::Choice(choices) => Some(Box::new(choices.iter().map(|choice| {
                PossibleValue::new(choice.name).help(choice.label.text(Locale::En))
            }))),
            _ => None,
        }
    }
}

pub(super) fn group_by_step(edits: Vec<(StepId, FieldEdit)>) -> Vec<(StepId, Vec<FieldEdit>)> {
    let mut groups: Vec<(StepId, Vec<FieldEdit>)> = Vec::new();
    for (step, edit) in edits {
        match groups.iter_mut().find(|(s, _)| *s == step) {
            Some((_, group)) => group.push(edit),
            None => groups.push((step, vec![edit])),
        }
    }
    groups
}
