/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use clap::{ArgGroup, Args};

use super::secret::Secret;
use vandelay_engine::error::Error;
use vandelay_engine::jmap::account::AccountSelector;
use vandelay_engine::net::auth::Auth;

#[derive(Args)]
#[command(group(ArgGroup::new("auth").required(true).args(["auth_basic", "auth_bearer"])))]
pub(super) struct AuthArgs {
    #[arg(long, value_name = "USER", help = "HTTP Basic user")]
    auth_basic: Option<String>,

    #[arg(
        long,
        value_name = "PASS",
        help = "Basic password (prefer $VANDELAY_PASSWORD or prompt)"
    )]
    auth_password: Option<String>,

    #[arg(
        long,
        value_name = "TOKEN",
        num_args = 0..=1,
        help = "Bearer token (value optional: falls back to $VANDELAY_TOKEN or prompt)"
    )]
    auth_bearer: Option<Option<String>>,
}

impl AuthArgs {
    pub(super) fn resolve(&self) -> Result<Auth, Error> {
        let flags = AuthFlags {
            basic: self.auth_basic.as_deref(),
            password: self.auth_password.as_deref(),
            bearer: self.auth_bearer.as_ref().map(Option::as_deref),
        };
        flags.resolve()
    }
}

#[derive(Clone, Copy)]
pub(super) struct AuthFlags<'a> {
    pub(super) basic: Option<&'a str>,
    pub(super) password: Option<&'a str>,
    pub(super) bearer: Option<Option<&'a str>>,
}

impl AuthFlags<'_> {
    pub(super) fn resolve(self) -> Result<Auth, Error> {
        if let Some(user) = self.basic {
            let password = Secret::resolve(self.password, "VANDELAY_PASSWORD", "password")?;
            return Ok(Auth::Basic {
                user: user.to_owned(),
                password: password.into_inner(),
            });
        }
        if self.password.is_some() {
            return Err(Error::Usage(
                "--auth-password is only valid together with --auth-basic".to_owned(),
            ));
        }
        let bearer = self.bearer.ok_or_else(|| {
            Error::Usage("exactly one of --auth-basic / --auth-bearer is required".to_owned())
        })?;
        let token = Secret::resolve(bearer, "VANDELAY_TOKEN", "bearer token")?;
        Ok(Auth::Bearer {
            token: token.into_inner(),
        })
    }
}

pub(super) struct AccountFlags {
    pub(super) id: Option<String>,
    pub(super) name: Option<String>,
}

impl AccountFlags {
    pub(super) fn resolve(self) -> Result<AccountSelector, Error> {
        match (self.id, self.name) {
            (Some(id), None) => Ok(AccountSelector::Id(id)),
            (None, Some(name)) => Ok(AccountSelector::Name(name)),
            _ => Err(Error::Usage(
                "exactly one of --account-id / --account-name is required".to_owned(),
            )),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/auth/tests.rs"]
mod tests;
