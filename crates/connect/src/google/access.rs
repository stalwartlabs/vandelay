/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use smallvec::{SmallVec, smallvec};
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::exchange::oauth::{OAuthError, OAuthFailure};
use vandelay_engine::gmail::{GmailApi, GmailClient, GmailError};
use vandelay_engine::import::Import;
use vandelay_engine::import::gmail::GmailImport;
use vandelay_engine::import::google::{GoogleApi, GoogleImport, OtherContacts, Surfaces};
use vandelay_engine::import::imap::SaslAuth;
use vandelay_engine::net::budget::{BudgetKey, BudgetLimits};
use vandelay_engine::net::token::TokenSource;
use vandelay_engine::net::token::google::SCOPE_IMAP_ADMIN;
use vandelay_stalwart::provision::desired::DomainName;

use super::{
    GROUPWARE_OTHER_SCOPES, GROUPWARE_SCOPES, OTHER_CONTACTS_SCOPE, Route, SETTINGS_SCOPES,
    ServiceKey, Source, token_error,
};
use crate::error::ConnectError;
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Configured, Credential, Cx, DkimKey, Groupware, LoginForm,
    Loss, Method, Principal, PrincipalKind, Reason,
};

pub const USER_LIMITS: BudgetLimits = BudgetLimits {
    requests: 15,
    connections: 15,
};
pub const API_WORKERS: usize = 2;
pub const API_USER_LIMITS: BudgetLimits = BudgetLimits {
    requests: API_WORKERS as u64,
    connections: API_WORKERS as u64,
};
pub const PROJECT_LIMITS: BudgetLimits = BudgetLimits {
    requests: 64,
    connections: 64,
};

impl Source {
    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.endpoints.imap.url,
            sieve: None,
            master: None,
            cleartext: self.endpoints.imap.cleartext,
            host_connections: None,
        }
    }

    fn check_api(
        &self,
        key: &ServiceKey,
        user: &str,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let token = self.token(key, user, SETTINGS_SCOPES, cx)?;
        let api = GmailApi::new(
            GmailClient::new(token, Source::options(cx)),
            &self.endpoints.gmail,
            user,
        );
        api.messages_total().map_err(Error::from)?;
        let labels = api.labels().map_err(Error::from)?;
        let user_labels = labels.iter().filter(|label| label.is_user()).count();
        Ok(AccessCheck {
            login: LoginForm::Token,
            inbox: true,
            folders: u32::try_from(user_labels)
                .unwrap_or(u32::MAX)
                .saturating_add(1),
            sieve: Access::No(Reason::NotProvided),
            dav: Access::No(Reason::NotProvided),
            settings: Access::Untested,
        })
    }

    fn check_groupware(
        &self,
        key: &ServiceKey,
        user: &str,
        cx: &Cx<'_>,
    ) -> Result<Access, ConnectError> {
        let token = match self.prepared(key, user, GROUPWARE_SCOPES, cx)? {
            Ok(token) => token,
            Err(text) => return Ok(Access::No(Reason::Failed(text.into()))),
        };
        let api = GoogleApi::new(
            GmailClient::new(token, Source::options(cx)),
            &self.endpoints.calendar,
            &self.endpoints.people,
            user,
        );
        match api.calendars() {
            Ok(_) => Ok(Access::Yes(Method::RestApi)),
            Err(GmailError::Refused(text) | GmailError::NotACalendarUser(text)) => {
                Ok(Access::No(Reason::Failed(text.into())))
            }
            Err(error) => Err(Error::from(error).into()),
        }
    }

    fn prepared(
        &self,
        key: &ServiceKey,
        subject: &str,
        scope: &str,
        cx: &Cx<'_>,
    ) -> Result<Result<TokenSource, String>, ConnectError> {
        cx.cancel.check()?;
        let token = self.grant(key, subject, scope, cx)?;
        match token.prepare() {
            Ok(()) => Ok(Ok(token)),
            Err(OAuthError(text, OAuthFailure::Refused)) => Ok(Err(text)),
            Err(error) => Err(token_error(error)),
        }
    }

    pub(super) fn probe_grant(
        &self,
        key: &ServiceKey,
        scope: &str,
        method: Method,
        cx: &Cx<'_>,
    ) -> Result<Access, ConnectError> {
        let admin = self.plan.admin.as_str();
        Ok(match self.prepared(key, admin, scope, cx)? {
            Ok(_) => Access::Yes(method),
            Err(text) => Access::No(Reason::Failed(text.into())),
        })
    }

    pub(super) fn probe_mail(&self, key: &ServiceKey, cx: &Cx<'_>) -> Result<Access, ConnectError> {
        let (scope, method) = match self.plan.route {
            Route::Api => (SETTINGS_SCOPES, Method::RestApi),
            Route::Imap => (SCOPE_IMAP_ADMIN, Method::Imap),
        };
        self.probe_grant(key, scope, method, cx)
    }

    fn groupware_token(
        &self,
        key: &ServiceKey,
        user: &str,
        cx: &Cx<'_>,
        losses: &mut Vec<Loss>,
    ) -> Result<Option<(TokenSource, OtherContacts)>, ConnectError> {
        let other = match self.prepared(key, user, GROUPWARE_OTHER_SCOPES, cx)? {
            Ok(token) => return Ok(Some((token, OtherContacts::Include))),
            Err(text) => text,
        };
        Ok(match self.prepared(key, user, GROUPWARE_SCOPES, cx)? {
            Ok(token) => {
                losses.push(Loss::item(format_args!(
                    "Google Other contacts of {user} are not migrated: Google refused a token for {OTHER_CONTACTS_SCOPE} ({other})"
                )));
                Some((token, OtherContacts::Exclude))
            }
            Err(text) => {
                losses.push(Loss::item(format_args!(
                    "Google calendars and contacts of {user} are not migrated: Google refused a token for {GROUPWARE_SCOPES} ({text})"
                )));
                None
            }
        })
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        if !account.has_gmail() {
            return Ok(AccountAccess {
                imports: SmallVec::new(),
                losses: Vec::new(),
            });
        }
        let key = self.key(cx)?;
        let user = account.address.as_str();
        let (import, limits): (Import, _) = match self.plan.route {
            Route::Api => (
                GmailImport {
                    api_base: self.endpoints.gmail.to_string(),
                    user: user.to_owned(),
                    token: self.grant(&key, user, SETTINGS_SCOPES, cx)?,
                    include: Vec::new(),
                    exclude: Vec::new(),
                    exclude_special: Vec::new(),
                    connections: API_WORKERS,
                    source_change: SourceChange::Reject,
                }
                .into(),
                API_USER_LIMITS,
            ),
            Route::Imap => (
                self.mail()
                    .imap_import(
                        SaslAuth::Bearer {
                            user: user.to_owned(),
                            token: self.grant(&key, user, SCOPE_IMAP_ADMIN, cx)?,
                        }
                        .into(),
                    )
                    .into(),
                USER_LIMITS,
            ),
        };
        let mut losses = Vec::new();
        let groupware = match cx.groupware {
            Groupware::Read => self.groupware_token(&key, user, cx, &mut losses)?,
            Groupware::Skip => None,
        };
        let project = key.client_email;
        let budgets: SmallVec<[(BudgetKey, BudgetLimits); 2]> = smallvec![
            (BudgetKey::Tenant(project.clone()), PROJECT_LIMITS),
            (
                BudgetKey::GoogleUser {
                    project,
                    user: user.into(),
                },
                limits,
            ),
        ];
        let mut imports: SmallVec<[Configured; 4]> = smallvec![Configured {
            import,
            budgets: budgets.clone(),
        }];
        if let Some((token, other_contacts)) = groupware {
            imports.push(Configured {
                import: GoogleImport {
                    calendar_base: self.endpoints.calendar.to_string(),
                    people_base: self.endpoints.people.to_string(),
                    user: user.to_owned(),
                    token,
                    surfaces: Surfaces::Both,
                    other_contacts,
                    source_change: SourceChange::Reject,
                }
                .into(),
                budgets,
            });
        }
        Ok(AccountAccess { losses, imports })
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        if !account.has_gmail() {
            return Ok(AccessCheck {
                login: LoginForm::Token,
                inbox: false,
                folders: 0,
                sieve: Access::No(Reason::NotProvided),
                dav: Access::No(Reason::NotProvided),
                settings: Access::No(Reason::NotProvided),
            });
        }
        let user = account.address.as_str();
        let key = self.key(cx)?;
        let check = match self.plan.route {
            Route::Api => self.check_api(&key, user, cx)?,
            Route::Imap => {
                let token = self.token(&key, user, SCOPE_IMAP_ADMIN, cx)?;
                self.mail().check(Login::Bearer(&token), user, cx)?
            }
        };
        let dav = match cx.groupware {
            Groupware::Read => self.check_groupware(&key, user, cx)?,
            Groupware::Skip => Access::Untested,
        };
        Ok(AccessCheck {
            sieve: Access::No(Reason::NotProvided),
            settings: Access::Untested,
            dav,
            ..check
        })
    }

    pub fn credential(
        &self,
        _account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<Credential, ConnectError> {
        Ok(Credential::None)
    }

    pub fn dkim(
        &self,
        _domain: &DomainName,
        _cx: &Cx<'_>,
    ) -> Result<Option<DkimKey>, ConnectError> {
        Ok(None)
    }
}

impl Principal {
    pub(super) fn has_gmail(&self) -> bool {
        matches!(self.kind, PrincipalKind::User)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/google/access/tests.rs"]
mod tests;
