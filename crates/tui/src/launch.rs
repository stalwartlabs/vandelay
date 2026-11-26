/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;
use std::{env, fs};

use clap::Args;
use vandelay_migrate::flow::api::Actor;

use crate::theme::Palette;

const USER_VARS: [&str; 2] = ["USER", "USERNAME"];
const HOST_VARS: [&str; 2] = ["HOSTNAME", "COMPUTERNAME"];
const HOST_FILE: &str = "/etc/hostname";
const UNKNOWN_USER: &str = "unknown";
const UNKNOWN_HOST: &str = "localhost";

#[derive(Args, Debug)]
pub struct TuiArgs {
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "root",
        help = "Open or create the migration project in DIR"
    )]
    pub project: Option<PathBuf>,
    #[arg(
        long,
        value_name = "DIR",
        help = "List and create projects under DIR (default: the current directory)"
    )]
    pub root: Option<PathBuf>,
    #[arg(
        long,
        value_name = "FILE",
        help = "Unlock the project's secrets with the key in FILE instead of a passphrase"
    )]
    pub key_file: Option<PathBuf>,
    #[arg(long, value_enum, value_name = "PALETTE", help = "Colour palette")]
    pub theme: Option<Palette>,
    #[arg(long, help = "No colours (also NO_COLOR or TERM=dumb)")]
    pub no_color: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colour {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opening {
    Root(PathBuf),
    Project(PathBuf),
}

#[derive(Debug)]
pub struct Launch {
    pub opening: Opening,
    pub palette: Palette,
    pub actor: Actor,
    pub key_file: Option<PathBuf>,
}

impl Launch {
    pub fn from_args(args: TuiArgs, colour: Colour) -> Launch {
        let colourless = args.no_color
            || match colour {
                Colour::Auto => disabled_by_env(),
                Colour::Always => false,
                Colour::Never => true,
            };
        let colorterm = env::var("COLORTERM").ok();
        let palette = Palette::choose(args.theme, colourless, colorterm.as_deref());
        let opening = match (args.project, args.root) {
            (Some(dir), _) => Opening::Project(dir),
            (None, Some(root)) => Opening::Root(root),
            (None, None) => Opening::Root(PathBuf::from(".")),
        };
        Launch {
            opening,
            palette,
            actor: actor(),
            key_file: args.key_file,
        }
    }
}

fn disabled_by_env() -> bool {
    env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
        || env::var_os("TERM").is_some_and(|term| term == "dumb")
}

fn actor() -> Actor {
    let first = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| env::var(name).ok().filter(|value| !value.is_empty()))
    };
    let host = first(&HOST_VARS)
        .or_else(|| {
            fs::read_to_string(HOST_FILE)
                .ok()
                .map(|text| text.trim().to_owned())
        })
        .filter(|host| !host.is_empty());
    Actor::Tui {
        user: first(&USER_VARS)
            .unwrap_or_else(|| UNKNOWN_USER.to_owned())
            .into_boxed_str(),
        host: host
            .unwrap_or_else(|| UNKNOWN_HOST.to_owned())
            .into_boxed_str(),
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/tui/src/launch/tests.rs"]
mod tests;
