/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod api;
pub mod client;
pub mod error;

pub use api::{DEFAULT_API_BASE, GmailApi};
pub use client::GmailClient;
pub use error::GmailError;
