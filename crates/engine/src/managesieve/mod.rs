/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod client;
pub mod command;
pub mod error;
pub mod name;
pub mod response;
pub mod retry;
pub mod session;

pub use client::SieveClient;
pub use error::{NoError, SieveError};
pub use response::{Capabilities, ListedScript, ResponseBlock, Status, StatusLine, Token};
