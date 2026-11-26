/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::report::{Check, CheckCode, CheckStatus};

const OTHERS: u32 = 0o077;
const MODE: u32 = 0o7777;

pub(super) fn project_permissions(root: &Path) -> Check {
    let (status, detail) = match fs::metadata(root) {
        Ok(metadata) => {
            let mode = metadata.permissions().mode() & MODE;
            if mode & OTHERS == 0 {
                (
                    CheckStatus::Ok,
                    format!(
                        "{} is private to its owner (mode {mode:04o})",
                        root.display()
                    ),
                )
            } else {
                (
                    CheckStatus::Warn,
                    format!(
                        "{} has mode {mode:04o}: other local users can read the archives, \
                         state and logs below it; run chmod 700 on it",
                        root.display()
                    ),
                )
            }
        }
        Err(error) => (
            CheckStatus::Warn,
            format!("cannot read the mode of {}: {error}", root.display()),
        ),
    };
    Check::detail(
        CheckCode::ProjectPermissions,
        status,
        detail.into_boxed_str(),
    )
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/local/tests.rs"]
mod tests;
