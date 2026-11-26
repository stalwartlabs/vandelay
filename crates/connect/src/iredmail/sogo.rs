/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;
use vandelay_stalwart::provision::desired::EmailAddress;

use crate::error::ConnectError;
use crate::model::Loss;
use crate::plan::SecretRef;
use crate::rest::RestClient;
use crate::sogo::{self, Sogo};

const SYSTEM: &str = "iRedMail";
const FIELD: &str = "sogo.url";
const DISABLED: &str = "the mailbox is disabled, and SOGo does not resolve a disabled mailbox";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SogoPlan {
    pub url: Url,
    pub user: EmailAddress,
    pub password: SecretRef,
}

impl SogoPlan {
    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.password.resolve_paths(project_root);
    }

    pub(super) fn sogo(&self) -> Result<Sogo, ConnectError> {
        if !self.url.username().is_empty() || self.url.password().is_some() {
            return Err(ConnectError::UrlCredentials(FIELD));
        }
        if self.url.host_str().is_none()
            || self.url.query().is_some()
            || self.url.fragment().is_some()
            || !RestClient::encrypted(&self.url)
        {
            return Err(ConnectError::SourceUrl {
                field: FIELD,
                url: match self.url.host_str() {
                    Some(host) => format!("{}://{host}", self.url.scheme()),
                    None => format!("{}:", self.url.scheme()),
                }
                .into(),
            });
        }
        Ok(Sogo::new(SYSTEM, &self.user, &self.password, &self.url))
    }
}

pub(super) fn disabled(address: &EmailAddress) -> Loss {
    sogo::loss(address, DISABLED)
}

pub(super) fn not_configured(address: &EmailAddress) -> Loss {
    sogo::loss(address, sogo::NOT_CONFIGURED)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/iredmail/sogo/tests.rs"]
mod tests;
