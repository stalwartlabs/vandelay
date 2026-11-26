/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[cfg(vandelay_tests)]
use url::Url;
use vandelay_engine::exchange::oauth::Authority;

use crate::error::ConnectError;
use crate::microsoft::plan::Tenant;
#[cfg(vandelay_tests)]
use crate::test_origin;

pub const LOGIN: &str = "https://login.microsoftonline.com";
pub const GRAPH: &str = "https://graph.microsoft.com/v1.0";
pub const EWS: &str = "https://outlook.office365.com/EWS/Exchange.asmx";
#[cfg(vandelay_tests)]
pub const TEST_ORIGIN: &str = "VANDELAY_TESTS_MICROSOFT_ORIGIN";
#[cfg(vandelay_tests)]
const TEST_SCHEME: &str = "http";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub login: Box<str>,
    pub graph: Box<str>,
    pub ews: Box<str>,
}

impl Endpoints {
    pub fn microsoft() -> Endpoints {
        Endpoints {
            login: LOGIN.into(),
            graph: GRAPH.into(),
            ews: EWS.into(),
        }
    }

    pub fn resolve() -> Result<Endpoints, ConnectError> {
        #[cfg(vandelay_tests)]
        if let Some(origin) = test_origin::origin(TEST_ORIGIN, TEST_SCHEME)? {
            return Ok(Endpoints::at(&origin));
        }
        Ok(Endpoints::microsoft())
    }

    #[cfg(vandelay_tests)]
    pub fn at(origin: &Url) -> Endpoints {
        let origin = origin.as_str();
        let origin = origin.strip_suffix('/').unwrap_or(origin);
        Endpoints {
            login: origin.into(),
            graph: format!("{origin}/v1.0").into(),
            ews: format!("{origin}/EWS/Exchange.asmx").into(),
        }
    }

    pub fn authority(&self, tenant: &Tenant) -> Authority {
        Authority::new(format!("{}/{tenant}", self.login))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/microsoft/endpoints/tests.rs"]
mod tests;
