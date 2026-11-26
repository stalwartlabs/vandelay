/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use vandelay_migrate::flow::msg::Locale;

pub const LOCALE: Locale = Locale::En;

pub fn accounts(out: &mut String, count: u64) {
    let noun = if count == 1 { "account" } else { "accounts" };
    let _ = write!(out, "{count} {noun}");
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/tui/src/text/tests.rs"]
mod tests;
