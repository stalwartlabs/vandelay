/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::str::FromStr;

use url::Url;
use vandelay_connect::plan::SecretRef;
use vandelay_engine::net::tls::CertFingerprint;

use crate::flow::fields::FieldId;
use crate::flow::msg::Msg;
use crate::flow::value::ChoiceSpec;
use crate::flow::view::Issue;
use crate::plan::{AccountSelector, Plan, Scope, TargetAuth, TargetPlan, TlsTrust};

const BASIC: &str = "basic";
const BEARER: &str = "bearer";

pub const AUTH_KINDS: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: BASIC,
        label: Msg::AuthBasic,
    },
    ChoiceSpec {
        name: BEARER,
        label: Msg::AuthBearer,
    },
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthKind {
    #[default]
    Basic,
    Bearer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthKindError;

impl FromStr for AuthKind {
    type Err = AuthKindError;

    fn from_str(s: &str) -> Result<AuthKind, AuthKindError> {
        hashify::map!(s.as_bytes(), AuthKind, "basic" => AuthKind::Basic, "bearer" => AuthKind::Bearer)
            .copied()
            .ok_or(AuthKindError)
    }
}

impl fmt::Display for AuthKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AuthKind::Basic => BASIC,
            AuthKind::Bearer => BEARER,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetDraft {
    pub url: Option<Url>,
    pub auth: Option<AuthKind>,
    pub user: Option<Box<str>>,
    pub password: Option<SecretRef>,
    pub token: Option<SecretRef>,
    pub tls_pin: Option<CertFingerprint>,
    pub allow_ip: Option<bool>,
    pub account_name: Option<Box<str>>,
    pub account_id: Option<Box<str>>,
    pub scope: Option<Scope>,
}

impl TargetDraft {
    pub fn from_plan(plan: &Plan) -> TargetDraft {
        let mut draft = TargetDraft {
            scope: Some(plan.scope),
            ..TargetDraft::default()
        };
        let Some(TargetPlan {
            url,
            auth,
            allow_ip,
            tls,
            account,
        }) = &plan.target
        else {
            return draft;
        };
        draft.url = Some(url.clone());
        draft.allow_ip = Some(*allow_ip);
        match auth {
            TargetAuth::Basic { user, password } => {
                draft.auth = Some(AuthKind::Basic);
                draft.user = Some(user.clone());
                draft.password = Some(password.clone());
            }
            TargetAuth::Bearer { token } => {
                draft.auth = Some(AuthKind::Bearer);
                draft.token = Some(token.clone());
            }
        }
        draft.tls_pin = tls.pin();
        match account {
            Some(AccountSelector::Name(name)) => draft.account_name = Some(name.clone()),
            Some(AccountSelector::Id(id)) => draft.account_id = Some(id.clone()),
            None => {}
        }
        draft
    }

    pub fn is_basic(&self) -> bool {
        self.auth.unwrap_or_default() == AuthKind::Basic
    }

    pub fn is_bearer(&self) -> bool {
        self.auth.unwrap_or_default() == AuthKind::Bearer
    }

    pub fn single_account(&self) -> bool {
        self.scope != Some(Scope::Server)
    }

    pub fn single_account_by_id(&self) -> bool {
        self.single_account() && self.account_name.is_none()
    }

    pub fn fill_defaults(&mut self) {
        self.auth.get_or_insert_default();
        self.allow_ip.get_or_insert(true);
    }

    pub fn build_into(self, plan: &mut Plan) -> Result<(), FieldId> {
        let auth = match self.auth.ok_or(FieldId::TargetAuth)? {
            AuthKind::Basic => TargetAuth::Basic {
                user: self.user.ok_or(FieldId::TargetUser)?,
                password: self.password.ok_or(FieldId::TargetPassword)?,
            },
            AuthKind::Bearer => TargetAuth::Bearer {
                token: self.token.ok_or(FieldId::TargetToken)?,
            },
        };
        plan.target = Some(TargetPlan {
            url: self.url.ok_or(FieldId::TargetUrl)?,
            auth,
            allow_ip: self.allow_ip.ok_or(FieldId::TargetAllowIp)?,
            tls: TlsTrust::from_pin(self.tls_pin),
            account: self
                .account_name
                .map(AccountSelector::Name)
                .or(self.account_id.map(AccountSelector::Id)),
        });
        Ok(())
    }

    pub fn check(_: &Plan, _: &mut Vec<Issue>) {}
}
