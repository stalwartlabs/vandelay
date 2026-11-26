/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{TypeColumn, flat_id_table};

flat_id_table!(
    ZimbraIds,
    zimbra_ids,
    "sync_id_zimbra",
    "zimbra_id",
    TypeColumn::Token,
    "INSERT"
);

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/zimbra/tests.rs"]
mod tests;
