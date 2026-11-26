/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::exchange::graph::error::GraphError;
use crate::sync::pool::Weight;

pub mod auth;
pub mod calendar;
pub mod contacts;
pub mod coordinator;
pub mod files;
pub mod folders;
pub mod messages;
pub mod series;

pub use auth::GraphAuth;
pub use coordinator::{ContactPhotos, EventAttachments, GraphImport};

fn body_weight(downloaded: &(String, Result<Vec<u8>, GraphError>)) -> Weight {
    Weight::of(1, downloaded.1.as_ref().map_or(0, Vec::len))
}
