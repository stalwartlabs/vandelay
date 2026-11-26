/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod app;
pub mod error;
pub mod exec;
pub mod form;
pub mod hold;
pub mod job;
pub mod keymap;
pub mod launch;
pub mod msg;
pub mod runtime;
pub mod screens;
pub mod stream;
pub mod term;
pub mod text;
pub mod theme;
pub mod widgets;

use std::io::{self, IsTerminal};
use std::path::absolute;

use app::App;
use error::TuiError;
use term::TerminalGuard;

pub use launch::{Colour, Launch, Opening, TuiArgs};

pub fn is_interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub fn run(mut launch: Launch) -> Result<(), TuiError> {
    if !is_interactive() {
        return Err(TuiError::NotInteractive);
    }
    launch.opening = match launch.opening {
        Opening::Root(root) => Opening::Root(absolute(&root).unwrap_or(root)),
        Opening::Project(dir) => Opening::Project(absolute(&dir).unwrap_or(dir)),
    };
    let app = App::new(launch);
    let guard = TerminalGuard::enter()?;
    if let Some(farewell) = runtime::run(app, guard)? {
        eprintln!("{farewell}");
    }
    Ok(())
}
