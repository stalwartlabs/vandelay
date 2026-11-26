/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod account;
mod accounts;
mod cutover;
mod data;
mod provisioning;
mod proxy;
mod source;
mod start;
mod target;

pub use self::account::AccountDraft;
pub use self::accounts::AccountsDraft;
pub use self::cutover::{CutoverDraft, LOG_LEVELS};
pub use self::data::DataDraft;
pub use self::provisioning::{CATCH_ALL, EXISTING_ACCOUNTS, PASSWORD_POLICIES, ProvisioningDraft};
pub use self::proxy::ProxyDraft;
pub use self::source::{
    CLEARTEXT, GOOGLE_ROUTES, HOST_KINDS, HostKind, SQL_ENGINES, SYSTEMS, SourceDraft,
    USERDB_DRIVERS,
};
pub use self::start::StartDraft;
pub use self::target::{AUTH_KINDS, AuthKind, TargetDraft};

pub fn always<T>(_: &T) -> bool {
    true
}

pub fn never<T>(_: &T) -> bool {
    false
}
