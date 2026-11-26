/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod collections;
pub mod coordinator;
mod items;
pub mod local;
pub mod replace;
pub mod tree;

pub use coordinator::{DavImport, DavKindArg};
pub use local::LocalDavImport;

const MAX_DAV_CONNECTIONS: usize = 8;
