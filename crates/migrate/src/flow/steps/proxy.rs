/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use url::Url;
use vandelay_connect::plan::SecretRef;
use vandelay_engine::net::tls::CertFingerprint;

use crate::flow::fields::FieldId;
use crate::flow::view::Issue;
use crate::plan::value::Retired;
use crate::plan::{HostPort, Plan, ProxyPlan, TlsTrust};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyDraft {
    pub url: Option<Url>,
    pub token: Option<SecretRef>,
    pub tls_pin: Option<CertFingerprint>,
    pub old_destination: Option<Box<str>>,
    pub new_destination: Option<Box<str>>,
    pub source_internal: Option<HostPort>,
}

impl ProxyDraft {
    pub fn from_plan(plan: &Plan) -> ProxyDraft {
        let Some(ProxyPlan {
            admin_url,
            token,
            tls,
            old_destination,
            new_destination,
            source_internal,
            target_internal: _,
        }) = &plan.proxy
        else {
            return ProxyDraft::default();
        };
        ProxyDraft {
            url: Some(admin_url.clone()),
            token: Some(token.clone()),
            tls_pin: tls.pin(),
            old_destination: Some(old_destination.clone()),
            new_destination: Some(new_destination.clone()),
            source_internal: source_internal.clone(),
        }
    }

    pub fn has_proxy(&self) -> bool {
        self.url.is_some()
    }

    pub fn fill_defaults(&mut self) {}

    pub fn build_into(self, plan: &mut Plan) -> Result<(), FieldId> {
        plan.proxy = match self.url {
            Some(admin_url) => Some(ProxyPlan {
                admin_url,
                token: self.token.ok_or(FieldId::ProxyToken)?,
                tls: TlsTrust::from_pin(self.tls_pin),
                old_destination: self.old_destination.ok_or(FieldId::ProxyOldDestination)?,
                new_destination: self.new_destination.ok_or(FieldId::ProxyNewDestination)?,
                source_internal: self.source_internal,
                target_internal: Retired::default(),
            }),
            None => None,
        };
        Ok(())
    }

    pub fn check(plan: &Plan, issues: &mut Vec<Issue>) {
        plan.proxy_mode_issue(issues);
    }
}
