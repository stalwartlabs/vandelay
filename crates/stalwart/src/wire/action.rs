/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "@type")]
pub enum Action {
    ReloadSettings,
    InvalidateNegativeCaches,
    InvalidateCaches,
}

impl Action {
    pub const NAME: &'static str = "x:Action";

    pub fn name(self) -> &'static str {
        match self {
            Action::ReloadSettings => "ReloadSettings",
            Action::InvalidateNegativeCaches => "InvalidateNegativeCaches",
            Action::InvalidateCaches => "InvalidateCaches",
        }
    }

    pub fn permission(self) -> &'static str {
        match self {
            Action::ReloadSettings => "actionReloadSettings",
            Action::InvalidateNegativeCaches => "actionInvalidateNegativeCaches",
            Action::InvalidateCaches => "actionInvalidateCaches",
        }
    }
}
