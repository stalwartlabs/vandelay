/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};

use super::{JmapId, Set, XObject};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Role {
    #[serde(default, skip_serializing)]
    pub id: Option<JmapId>,
    #[serde(default)]
    pub description: Box<str>,
    #[serde(default)]
    pub role_ids: Set<JmapId>,
    #[serde(default)]
    pub enabled_permissions: Set<Box<str>>,
    #[serde(default)]
    pub disabled_permissions: Set<Box<str>>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RoleFilter {}

impl XObject for Role {
    const NAME: &'static str = "x:Role";
    type Filter<'a> = RoleFilter;
}
