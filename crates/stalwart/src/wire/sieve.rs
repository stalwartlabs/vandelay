/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};

use super::XObject;

const DEFAULT_MAX_REDIRECTS: u64 = 1;
const DEFAULT_MAX_OUT_MESSAGES: u64 = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SieveUserInterpreter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_redirects: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_out_messages: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SieveUserInterpreterFilter {}

impl SieveUserInterpreter {
    pub const SINGLETON: &'static str = "singleton";
    pub const PROPERTIES: &'static [&'static str] = &["maxRedirects", "maxOutMessages"];

    pub fn redirects(&self) -> usize {
        let cap = self
            .max_redirects
            .unwrap_or(DEFAULT_MAX_REDIRECTS)
            .min(self.max_out_messages.unwrap_or(DEFAULT_MAX_OUT_MESSAGES));
        usize::try_from(cap).unwrap_or(usize::MAX)
    }
}

impl XObject for SieveUserInterpreter {
    const NAME: &'static str = "x:SieveUserInterpreter";
    type Filter<'a> = SieveUserInterpreterFilter;
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/wire/sieve/tests.rs"]
mod tests;
