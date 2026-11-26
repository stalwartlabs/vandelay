/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod api;
pub mod audit;
pub mod backend;
pub mod cli;
pub mod confirmation;
pub mod datum;
pub mod detect;
pub mod edit;
pub mod error;
pub mod event;
pub mod fields;
pub mod guide;
pub mod id;
pub mod msg;
pub mod ops;
pub mod parse;
pub mod pending;
pub mod serve;
pub mod session;
pub mod status;
pub mod steps;
pub mod table;
pub mod value;
pub mod view;
pub mod wire;

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/tests.rs"]
mod tests;
