/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use super::name::SieveString;

#[derive(Debug, Clone, Copy)]
pub enum Command<'a> {
    Capability,
    StartTls,
    Logout,
    ListScripts,
    GetScript(&'a str),
    Authenticate {
        mechanism: &'a str,
        initial: Option<&'a str>,
    },
    Continuation(&'a str),
}

impl fmt::Display for Command<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Command::Capability => f.write_str("CAPABILITY")?,
            Command::StartTls => f.write_str("STARTTLS")?,
            Command::Logout => f.write_str("LOGOUT")?,
            Command::ListScripts => f.write_str("LISTSCRIPTS")?,
            Command::GetScript(name) => write!(f, "GETSCRIPT {}", SieveString(name))?,
            Command::Authenticate {
                mechanism,
                initial: None,
            } => write!(f, "AUTHENTICATE {}", SieveString(mechanism))?,
            Command::Authenticate {
                mechanism,
                initial: Some(initial),
            } => write!(
                f,
                "AUTHENTICATE {} {}",
                SieveString(mechanism),
                SieveString(initial)
            )?,
            Command::Continuation(payload) => write!(f, "{}", SieveString(payload))?,
        }
        f.write_str("\r\n")
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/managesieve/command/tests.rs"]
mod tests;
