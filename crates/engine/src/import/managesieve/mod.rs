/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod control;
mod plan;
mod run;

use crate::archive::sources::SourceChange;
use crate::net::stream::Cleartext;

pub use crate::net::sasl::SaslAuth;

pub struct ManageSieveImport {
    pub url: String,
    pub auth: SaslAuth,
    pub cleartext: Cleartext,
    pub source_change: SourceChange,
}
