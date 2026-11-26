/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod archive;
pub mod dav;
pub mod error;
pub mod exchange;
pub mod export;
#[cfg(vandelay_tests)]
pub mod failpoint;
pub mod gmail;
pub mod imap;
pub mod import;
pub mod inspect;
pub mod jmap;
pub mod logging;
pub mod managesieve;
pub mod net;
pub mod rules;
pub mod sieve;
pub mod sync;
pub mod types;
pub mod zimbra;

#[macro_export]
macro_rules! failpoint {
    ($failpoints:expr, $name:expr) => {{
        #[cfg(vandelay_tests)]
        $failpoints.hit($name);
    }};
}

#[macro_export]
macro_rules! failpoint_check {
    ($failpoints:expr, $name:expr) => {{
        #[cfg(vandelay_tests)]
        $failpoints.check($name)?;
    }};
}
