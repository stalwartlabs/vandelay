/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{TypeColumn, flat_id_table};

flat_id_table!(
    GmailIds,
    gmail_ids,
    "sync_id_gmail",
    "gmail_id",
    TypeColumn::Token,
    "INSERT"
);

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/gmail/tests.rs"]
mod tests;
