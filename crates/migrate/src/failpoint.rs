/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[cfg(vandelay_tests)]
use std::env;

#[cfg(vandelay_tests)]
use vandelay_engine::error::Error as EngineError;
use vandelay_engine::failpoint::Failpoints;

use crate::project::ProjectError;

macro_rules! failpoint_names {
    ($($name:literal),* $(,)?) => {
        pub const NAMES: &[&str] = &[$($name),*];

        pub fn is_known(name: &str) -> bool {
            hashify::set!(name.as_bytes(), $($name),*) || Failpoints::is_known(name)
        }
    };
}

failpoint_names!(
    "switch.after_create_account",
    "switch.after_export_archive",
    "switch.after_hold_logins",
    "switch.after_kick_source",
    "switch.after_final_delta",
    "switch.after_map_logins",
    "switch.after_kick",
    "switch.after_catch_up",
    "switch.after_verify",
    "provision.after_intent",
    "provision.after_create_answer",
    "archive.after_import",
);

pub fn from_env() -> Result<Failpoints, ProjectError> {
    #[cfg(vandelay_tests)]
    if let Ok(seconds) = env::var(RETRY_VARIABLE)
        && seconds.parse::<u32>().is_err()
    {
        return Err(ProjectError::Failpoint(EngineError::Usage(format!(
            "{RETRY_VARIABLE}: {seconds:?} is not a number of seconds"
        ))));
    }
    Failpoints::from_env(is_known).map_err(ProjectError::Failpoint)
}

#[cfg(vandelay_tests)]
pub const RETRY_VARIABLE: &str = "VANDELAY_FAILPOINT_RETRY";

#[cfg(vandelay_tests)]
pub fn retry_seconds() -> Option<u32> {
    env::var(RETRY_VARIABLE).ok()?.parse().ok()
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/migrate/src/failpoint/tests.rs"]
mod tests;
