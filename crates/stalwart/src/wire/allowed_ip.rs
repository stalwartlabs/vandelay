/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{JmapId, XObject};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedIp {
    #[serde(default, skip_serializing)]
    pub id: Option<JmapId>,
    pub address: Box<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Box<str>>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AllowedIpFilter<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<&'a str>,
}

impl XObject for AllowedIp {
    const NAME: &'static str = "x:AllowedIp";
    type Filter<'a> = AllowedIpFilter<'a>;
}
