/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use vandelay_engine::error::Error;

macro_rules! row_id {
    ($name:ident) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(i64);

        impl $name {
            pub const fn new(id: i64) -> $name {
                $name(id)
            }

            pub const fn get(self) -> i64 {
                self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

row_id!(AccountId);
row_id!(TaskId);
row_id!(AttemptId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Attempt(AttemptId),
    ReuseOnly,
}

impl AccountId {
    pub(crate) fn not_in_state(self) -> Error {
        Error::Account(format!("account {} is not in the project state", self.0))
    }
}
