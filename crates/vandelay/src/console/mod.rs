/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub use vandelay_engine::logging::{
    Column, Console, Counted, Grouped, Logo, Severity, Styled, Table, Tone,
};

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal};

use clap::ValueEnum;
use terminal_size::{Width, terminal_size_of};
#[cfg(feature = "tui")]
use vandelay_tui::Colour;

const NO_COLOR: &str = "NO_COLOR";
const TERM: &str = "TERM";
const DUMB_TERM: &str = "dumb";
const COLOR_FLAG: &str = "--color";
const COLOR_FLAG_EQ: &str = "--color=";
const END_OF_FLAGS: &str = "--";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    pub fn from_args(args: impl IntoIterator<Item = OsString>) -> ColorChoice {
        let mut choice = ColorChoice::Auto;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let Some(arg) = arg.to_str() else {
                continue;
            };
            let value = if arg == END_OF_FLAGS {
                break;
            } else if arg == COLOR_FLAG {
                args.next()
                    .and_then(|v| v.to_str().and_then(ColorChoice::parse))
            } else {
                arg.strip_prefix(COLOR_FLAG_EQ).and_then(ColorChoice::parse)
            };
            if let Some(value) = value {
                choice = value;
            }
        }
        choice
    }

    pub fn detect(self) -> Console {
        let choice = self.effective(
            env::var_os(NO_COLOR).as_deref(),
            env::var_os(TERM).as_deref(),
        );
        Console {
            out: choice.styled(io::stdout().is_terminal()),
            err: choice.styled(io::stderr().is_terminal()),
        }
    }

    fn parse(value: &str) -> Option<ColorChoice> {
        ColorChoice::from_str(value, true).ok()
    }

    fn styled(self, is_terminal: bool) -> Styled {
        match self {
            ColorChoice::Always => Styled::Ansi,
            ColorChoice::Never => Styled::Plain,
            ColorChoice::Auto if is_terminal => Styled::Ansi,
            ColorChoice::Auto => Styled::Plain,
        }
    }

    fn effective(self, no_color: Option<&OsStr>, term: Option<&OsStr>) -> ColorChoice {
        let plain_env = no_color.is_some_and(|v| !v.is_empty())
            || term.map_or(!cfg!(windows), |t| t == DUMB_TERM);
        match self {
            ColorChoice::Auto if plain_env => ColorChoice::Never,
            choice => choice,
        }
    }

    pub const fn clap(self) -> clap::ColorChoice {
        match self {
            ColorChoice::Auto => clap::ColorChoice::Auto,
            ColorChoice::Always => clap::ColorChoice::Always,
            ColorChoice::Never => clap::ColorChoice::Never,
        }
    }

    #[cfg(feature = "tui")]
    pub const fn tui(self) -> Colour {
        match self {
            ColorChoice::Auto => Colour::Auto,
            ColorChoice::Always => Colour::Always,
            ColorChoice::Never => Colour::Never,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn logo(self) -> Logo {
        let size = match self {
            Stream::Stdout => terminal_size_of(io::stdout()),
            Stream::Stderr => terminal_size_of(io::stderr()),
        };
        Logo::fitting(size.map(|(Width(columns), _)| columns))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/console/tests.rs"]
mod tests;
