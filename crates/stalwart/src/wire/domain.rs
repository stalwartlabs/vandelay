/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{JmapId, Set, XObject};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Domain {
    #[serde(default, skip_serializing)]
    pub id: Option<JmapId>,
    pub name: Box<str>,
    #[serde(default, skip_serializing_if = "Set::is_empty")]
    pub aliases: Set<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catch_all_address: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dkim_management: Option<DkimManagement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_relaying: Option<bool>,
    #[serde(default, skip_serializing, with = "time::serde::rfc3339::option")]
    pub created_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "@type")]
pub enum DkimManagement {
    Automatic,
    Manual,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainFilter<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aliases: Option<&'a str>,
}

impl XObject for Domain {
    const NAME: &'static str = "x:Domain";
    type Filter<'a> = DomainFilter<'a>;
}
