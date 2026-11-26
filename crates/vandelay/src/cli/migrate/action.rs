/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;

use clap::{Arg, ArgAction, ArgGroup, ArgMatches, Command, value_parser};
use vandelay_migrate::flow::api::{
    ActionChoice, ActionOn, Confirmation, FinishStep, FinishSteps, Request,
};
use vandelay_migrate::flow::cli::ActionTarget;
use vandelay_migrate::flow::confirmation::ConfirmationError;
use vandelay_migrate::flow::id::{ActionId, TableId};
use vandelay_migrate::flow::msg::Locale;
use vandelay_migrate::flow::table::SelectionRef;
use vandelay_migrate::jobs::VerifyDepth;
use vandelay_migrate::preflight::SampleSize;

const ACCOUNTS: &str = "accounts";
const ALL: &str = "all";
const DOMAIN: &str = "domain";
const CONFIRM: &str = "confirm";
const BARE_COUNT: &str = "a bare count is not a confirmation: run the command without --confirm and pass back the N:TOKEN it prints";
const MALFORMED_CONFIRMATION: &str = "expected N:TOKEN, as printed by a run without --confirm";
const CONFIRMABLE: &str = "confirmable";
const DOMAIN_VARIANTS: &str = "domain-variants";
const FULL: &str = "full";
const PASSWORDS_DELIVERED: &str = "passwords-delivered";
const SAMPLE: &str = "sample";
const ONLY: &str = "only";
const WAIT: &str = "wait";
const PLAN: &str = "plan";
const RUN: &str = "run";
const RUN_RETRIES: &str = "A plain run also retries the failed step of each account whose switch stopped on a failure, once per run, as retry-step does; it never continues past a failure.";
const TARGETS: &str = "targets";
const VARIANTS: &str = "variants";
pub(super) const CUTOVER_CHECK: &str = "cutover-check";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActionCall {
    pub request: Request,
    pub wait: bool,
    pub plan: Option<PathBuf>,
}

impl ActionCall {
    pub(super) fn request(request: Request) -> ActionCall {
        ActionCall {
            request,
            wait: false,
            plan: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Parsed {
    Action(ActionCall),
    Checklist { domain: Option<Box<str>> },
}

pub(super) fn names() -> impl Iterator<Item = &'static str> {
    let actions = ActionId::ALL.iter().filter_map(|action| {
        let cli = action.cli();
        cli.flag.is_none().then_some(cli.command)
    });
    actions.chain([CUTOVER_CHECK])
}

pub(super) fn is_command(name: &str) -> bool {
    name == CUTOVER_CHECK || base(name).is_some()
}

fn base(name: &str) -> Option<ActionId> {
    ActionId::from_name(name.as_bytes()).filter(|action| action.cli().flag.is_none())
}

fn group(name: &str) -> impl Iterator<Item = ActionId> + '_ {
    ActionId::ALL
        .iter()
        .copied()
        .filter(move |action| *action != ActionId::Pipeline && action.cli().command == name)
}

pub(super) fn command(name: &'static str) -> Command {
    let about = base(name).map_or("Show or confirm the domain cutover checklist", |action| {
        action.label().text(Locale::En)
    });
    let mut command = Command::new(name).about(about);
    if name == RUN {
        command = command.after_help(RUN_RETRIES);
    }
    let base_action = base(name);
    let base_target = base_action.map(ActionId::target);
    let mut variants = Vec::new();
    let mut confirmable = Vec::new();
    let mut domain_variants = Vec::new();
    for action in group(name) {
        let flag = action.cli().flag;
        if let Some(flag) = flag {
            let mut arg = Arg::new(flag)
                .long(flag)
                .action(ArgAction::SetTrue)
                .help(action.label().text(Locale::En));
            if base_target == Some(ActionTarget::Accounts)
                && action.target() != ActionTarget::Accounts
            {
                arg = arg.conflicts_with(TARGETS);
            }
            command = command.arg(arg);
            variants.push(flag);
            if action.needs_confirm() {
                confirmable.push(flag);
            }
            if action.target() == ActionTarget::Domain {
                domain_variants.push(flag);
            }
        }
        command = match action {
            ActionId::Switch => command.arg(
                Arg::new(PASSWORDS_DELIVERED)
                    .long(PASSWORDS_DELIVERED)
                    .action(ArgAction::SetTrue)
                    .help("Confirm that users who get a temporary password have received it"),
            ),
            ActionId::Preflight => command.arg(
                Arg::new(SAMPLE)
                    .long(SAMPLE)
                    .value_name("N")
                    .value_parser(parse_sample)
                    .help(
                        "Dry-run this many selected user accounts (1 to 50, default 3), one after \
                         another: each one adds its own dry run to pre-flight's time",
                    ),
            ),
            ActionId::Verify => command.arg(
                Arg::new(FULL)
                    .long(FULL)
                    .action(ArgAction::SetTrue)
                    .help("Compare every item instead of a sample"),
            ),
            ActionId::Finish => command.arg(
                Arg::new(ONLY)
                    .long(ONLY)
                    .value_name("STEP,...")
                    .value_delimiter(',')
                    .action(ArgAction::Append)
                    .value_parser(
                        FinishStep::ALL
                            .iter()
                            .map(|step| step.name())
                            .collect::<Vec<_>>(),
                    )
                    .help(
                        "Run only these finish steps (default: catch-all,allowed-ip; \
                         archives and vault cannot be undone and run only when named)",
                    ),
            ),
            _ => command,
        };
        if action.needs_confirm() && !has(&command, CONFIRM) {
            command = command.arg(
                Arg::new(CONFIRM)
                    .long(CONFIRM)
                    .value_name("N:TOKEN")
                    .value_parser(parse_confirmation)
                    .help("Confirm with the count and token printed by a run without --confirm"),
            );
        }
    }
    if !variants.is_empty() {
        command = command.group(ArgGroup::new(VARIANTS).args(variants));
    }
    if has(&command, CONFIRM) && !base_action.is_some_and(ActionId::needs_confirm) {
        command = command
            .group(ArgGroup::new(CONFIRMABLE).args(confirmable).multiple(true))
            .mut_arg(CONFIRM, |arg| arg.requires(CONFIRMABLE));
    }
    let targets = |target| group(name).any(|action| action.target() == target);
    if targets(ActionTarget::Accounts) {
        command = command
            .arg(
                Arg::new(ACCOUNTS)
                    .long(ACCOUNTS)
                    .value_name("ADDRESS,...")
                    .value_delimiter(',')
                    .action(ArgAction::Append)
                    .help(if name == RUN {
                        "Act on these accounts (default: the open selection; --rerun needs --accounts or --all); prefix an address with source: or target: (case-sensitive) to match only that side"
                    } else if base_action.is_some_and(ActionId::takes_default_selection) {
                        "Act on these accounts (default: the open selection); prefix an address with source: or target: (case-sensitive) to match only that side"
                    } else {
                        "Act on these accounts; prefix an address with source: or target: (case-sensitive) to match only that side"
                    }),
            )
            .arg(
                Arg::new(ALL)
                    .long(ALL)
                    .action(ArgAction::SetTrue)
                    .help("Act on every account the action applies to now"),
            )
            .group(ArgGroup::new(TARGETS).args([ACCOUNTS, ALL]));
    }
    if name == CUTOVER_CHECK || targets(ActionTarget::Domain) {
        let arg = Arg::new(DOMAIN)
            .long(DOMAIN)
            .value_name("DOMAIN")
            .help("The source domain");
        command = if name == CUTOVER_CHECK || base_target == Some(ActionTarget::Domain) {
            command.arg(arg)
        } else {
            command
                .group(
                    ArgGroup::new(DOMAIN_VARIANTS)
                        .args(domain_variants)
                        .multiple(true),
                )
                .arg(arg.requires(DOMAIN_VARIANTS))
        };
    }
    if name == RUN {
        command = command.arg(
            Arg::new(PLAN)
                .long(PLAN)
                .value_name("FILE")
                .value_parser(value_parser!(PathBuf))
                .conflicts_with_all([VARIANTS, TARGETS])
                .help("Load this plan into the project, then run the unattended pipeline"),
        );
    }
    command.arg(
        Arg::new(WAIT)
            .long(WAIT)
            .action(ArgAction::SetTrue)
            .help("Wait until the accepted work has finished"),
    )
}

fn parse_sample(raw: &str) -> Result<SampleSize, String> {
    raw.parse::<u16>()
        .ok()
        .and_then(SampleSize::new)
        .ok_or_else(|| SampleSize::OUT_OF_RANGE.to_owned())
}

fn parse_confirmation(raw: &str) -> Result<Confirmation, &'static str> {
    raw.parse().map_err(|error| match error {
        ConfirmationError::BareCount => BARE_COUNT,
        ConfirmationError::Malformed => MALFORMED_CONFIRMATION,
    })
}

fn has(command: &Command, id: &str) -> bool {
    command.get_arguments().any(|arg| arg.get_id() == id)
}

pub(super) fn parse(name: &str, matches: &ArgMatches) -> Result<Parsed, String> {
    let plan = matches.try_get_one::<PathBuf>(PLAN).ok().flatten().cloned();
    let chosen = match plan {
        Some(_) => Some(ActionId::Pipeline),
        None => {
            group(name).find(|action| action.cli().flag.is_some_and(|flag| matches.get_flag(flag)))
        }
    };
    let domain = matches
        .try_get_one::<String>(DOMAIN)
        .ok()
        .flatten()
        .map(|domain| Box::<str>::from(domain.trim()));
    let Some(action) = chosen.or_else(|| base(name)) else {
        return Ok(Parsed::Checklist { domain });
    };
    let on = match action.target() {
        ActionTarget::Project => ActionOn::Project,
        ActionTarget::Domain => ActionOn::Domain(
            domain
                .ok_or_else(|| format!("--{} needs --domain", action.cli().flag.unwrap_or(name)))?,
        ),
        ActionTarget::Accounts => match accounts(matches) {
            SelectionRef::Selection(_) if !action.takes_default_selection() => {
                return Err(format!("{} needs --accounts or --all", action.cli()));
            }
            selection => ActionOn::Accounts(selection),
        },
    };
    let choice = match action {
        ActionId::Switch if matches.get_flag(PASSWORDS_DELIVERED) => {
            ActionChoice::PasswordsDelivered
        }
        ActionId::Preflight => matches
            .get_one::<SampleSize>(SAMPLE)
            .map_or(ActionChoice::None, |sample| ActionChoice::Sample(*sample)),
        ActionId::Verify if matches.get_flag(FULL) => ActionChoice::Depth(VerifyDepth::Full),
        ActionId::Finish => ActionChoice::Finish {
            steps: match matches.get_many::<String>(ONLY) {
                Some(steps) => steps
                    .filter_map(|step| FinishStep::from_name(step.as_bytes()))
                    .collect(),
                None => FinishSteps::DEFAULT,
            },
        },
        _ => ActionChoice::None,
    };
    Ok(Parsed::Action(ActionCall {
        request: Request::Action {
            action,
            on,
            choice,
            confirm: matches
                .try_get_one::<Confirmation>(CONFIRM)
                .ok()
                .flatten()
                .copied(),
        },
        wait: matches.get_flag(WAIT),
        plan,
    }))
}

fn accounts(matches: &ArgMatches) -> SelectionRef {
    match matches.get_many::<String>(ACCOUNTS) {
        Some(addresses) => SelectionRef::Addresses(
            addresses
                .map(|address| address.trim())
                .filter(|address| !address.is_empty())
                .map(Box::from)
                .collect(),
        ),
        None if matches.get_flag(ALL) => SelectionRef::All,
        None => SelectionRef::Selection(TableId::Accounts),
    }
}
