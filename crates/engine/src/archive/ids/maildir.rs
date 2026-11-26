/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::folder_id_table;

folder_id_table!(
    MaildirIds,
    maildir_ids,
    "sync_id_maildir",
    "INSERT",
    String,
    unique_id: &str => String = "''"
);

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/maildir/tests.rs"]
mod tests;
