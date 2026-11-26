/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserializer, Serializer};
use time::serde::rfc3339;
use time::{OffsetDateTime, UtcOffset};

pub fn serialize<S: Serializer>(at: &OffsetDateTime, serializer: S) -> Result<S::Ok, S::Error> {
    rfc3339::serialize(&at.to_offset(UtcOffset::UTC), serializer)
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<OffsetDateTime, D::Error> {
    rfc3339::deserialize(deserializer).map(|at| at.to_offset(UtcOffset::UTC))
}
