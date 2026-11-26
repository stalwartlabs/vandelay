/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::{env, process};

mod cli;
mod console;

use cli::{Action, Cli};
use console::ColorChoice;
use vandelay_engine::error::ExitStatus;

fn main() {
    let choice = ColorChoice::from_args(env::args_os());
    let console = choice.detect();
    let status = match Cli::try_parse_styled(choice, console) {
        Ok(cli) => match cli.resolve() {
            Ok(action) => action.with_console(console).run(),
            Err(err) => Action::fail(console, &err),
        },
        Err(err) => {
            let _ = err.print();
            if err.use_stderr() {
                ExitStatus::Usage
            } else {
                ExitStatus::Ok
            }
        }
    };
    process::exit(status.code());
}
