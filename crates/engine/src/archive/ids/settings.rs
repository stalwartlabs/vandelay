/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::{TypeColumn, flat_id_table};

flat_id_table!(
    SettingsIds,
    settings_ids,
    "sync_id_settings",
    "origin_key",
    TypeColumn::Token,
    "INSERT"
);
