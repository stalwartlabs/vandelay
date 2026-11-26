/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use smallvec::smallvec;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_stalwart::provision::desired::EmailAddress;

use crate::plan::{HostAccessPlan, PlanSecrets, PlanValueError, SecretRef, SecretSlot};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PlanTable", into = "PlanTable")]
pub struct Plan {
    pub service_account: SecretRef,
    pub admin: EmailAddress,
    pub route: Route,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "&'static str")]
pub enum Route {
    #[default]
    Api,
    Imap,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanTable {
    service_account: SecretRef,
    admin: EmailAddress,
    #[serde(default)]
    route: Route,
}

impl TryFrom<PlanTable> for Plan {
    type Error = PlanValueError;

    fn try_from(table: PlanTable) -> Result<Plan, PlanValueError> {
        if table.service_account == SecretRef::Ask {
            return Err(PlanValueError::ServiceAccountAsk);
        }
        Ok(Plan {
            service_account: table.service_account,
            admin: table.admin,
            route: table.route,
        })
    }
}

impl From<Plan> for PlanTable {
    fn from(plan: Plan) -> PlanTable {
        PlanTable {
            service_account: plan.service_account,
            admin: plan.admin,
            route: plan.route,
        }
    }
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        smallvec![(SecretSlot::ServiceAccountKey, &self.service_account)]
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        TlsPolicy::Verify
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        None
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.service_account.resolve_paths(project_root);
    }
}

impl Route {
    pub const fn name(self) -> &'static str {
        match self {
            Route::Api => "api",
            Route::Imap => "imap",
        }
    }
}

impl From<Route> for &'static str {
    fn from(route: Route) -> &'static str {
        route.name()
    }
}

impl TryFrom<String> for Route {
    type Error = PlanValueError;

    fn try_from(name: String) -> Result<Route, PlanValueError> {
        name.parse()
    }
}

impl FromStr for Route {
    type Err = PlanValueError;

    fn from_str(name: &str) -> Result<Route, PlanValueError> {
        hashify::fnc_map!(name.as_bytes(),
            "api" => Ok(Route::Api),
            "imap" => Ok(Route::Imap),
            _ => Err(PlanValueError::Route(name.into()))
        )
    }
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/google/plan/tests.rs"]
mod tests;
