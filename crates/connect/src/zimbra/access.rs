/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::hash_map::Entry;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use regex::Regex;
use serde::de::IgnoredAny;
use smallvec::{SmallVec, smallvec};
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::dav::discover::DavPrincipal;
use vandelay_engine::imap::session::IMAP;
use vandelay_engine::import::dav::DavImport;
use vandelay_engine::import::imap::SaslCredential;
use vandelay_engine::import::zimbra::folders::Folders;
use vandelay_engine::import::zimbra::{ZimbraContent, ZimbraImport};
use vandelay_engine::net::auth::Auth;
use vandelay_engine::net::budget::{BudgetKey, BudgetLimits};
use vandelay_engine::net::token::Secret;
use vandelay_engine::net::token::registry::{CredentialDigest, TokenKey};
use vandelay_engine::zimbra::Endpoints as RestEndpoints;
use vandelay_engine::zimbra::api::FolderAnswer as MailFolders;
use vandelay_stalwart::provision::desired::EmailAddress;
use zeroize::Zeroizing;

use super::api::{BY_NAME, DelegateQuery, Delegated, FolderAnswer, NoArguments};
use super::hashes::{HashEntry, Hashes};
use super::inventory::{MailboxState, Reach};
use super::soap::{By, DELEGATE_AUTH, GET_FOLDER, Route, Validity};
use super::{
    AUTH_COOKIE, COOKIE, DAV_CONNECTIONS, DAV_HOMES, DAV_ROOT, DELEGATE_SCOPE, DELEGATED_SECONDS,
    HASH_AMBIGUOUS, HASHES_UNREAD, Issued, MAIL_FIELD, MILLIS, MULTIGET_BATCH, PRINCIPALS,
    REST_CONNECTIONS, REUSE_SHARE, SHORT_DELEGATION, Source, URL_FIELD, holds_no_mailbox,
    mountpoint_pattern, origin, unexpected,
};
use crate::error::{ConnectError, NoMailReason};
use crate::host::{HostCommand, HostError, ZmprovQuery};
use crate::mail::Login;
use crate::model::{
    Access, AccessCheck, AccountAccess, Configured, Credential, Cx, Groupware, LoginForm,
    Principal, PrincipalKind, Reason,
};
use crate::plan::{Cleartext, SecretSlot};

impl Source {
    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let reach = match self.snapshot_of(account, cx)?.reach(&account.address) {
            Some((MailboxState::Present { .. }, reach)) => reach,
            Some(_) => return Ok(AccountAccess::default()),
            None if holds_no_mailbox(account) => return Ok(AccountAccess::default()),
            None => {
                return Err(ConnectError::UnknownAccount(
                    account.address.as_str().into(),
                ));
            }
        };
        let mut access = AccountAccess {
            imports: SmallVec::new(),
            losses: Vec::new(),
        };
        let rest = self.rest_access(&account.address, cx)?;
        match reach {
            Reach::Imap => {
                let auth = Login::Master(&self.master).sasl(account.address.as_str(), cx)?;
                let mut import = self.mail().imap_import(SaslCredential::Direct(auth));
                import.exclude = self.mountpoints(&account.address, cx)?;
                access.imports.push(Configured {
                    import: import.into(),
                    budgets: self.mail().host_budget(&self.imap, &IMAP)?,
                });
            }
            Reach::Closed | Reach::ImapOff | Reach::UserImapOff => {
                access.imports.push(rest(ZimbraContent::Mail));
            }
        }
        if cx.groupware == Groupware::Read {
            self.dav_imports(&account.address, cx, &mut access)?;
        }
        access.imports.push(rest(ZimbraContent::Files));
        Ok(access)
    }

    fn rest_folders(&self, address: &EmailAddress, cx: &Cx<'_>) -> Result<Folders, ConnectError> {
        let soap = self.session(cx)?;
        let tree: MailFolders = soap.call(
            GET_FOLDER,
            &NoArguments {},
            Route::Account(address.as_str()),
        )?;
        Folders::all(&tree).map_err(|error| unexpected(GET_FOLDER, &error.to_string()))
    }

    fn rest_access<'s>(
        &'s self,
        address: &'s EmailAddress,
        cx: &Cx<'_>,
    ) -> Result<impl Fn(ZimbraContent) -> Configured + 's, ConnectError> {
        let soap = self.session(cx)?;
        soap.call::<_, IgnoredAny>(
            GET_FOLDER,
            &NoArguments {},
            Route::Account(address.as_str()),
        )?;
        let token = soap.token()?;
        let mail = origin(&self.mail_soap, MAIL_FIELD)?;
        let admin = origin(&self.plan.url, URL_FIELD)?;
        let budgets: SmallVec<[(BudgetKey, BudgetLimits); 2]> = if mail.0 == admin.0 {
            smallvec![mail]
        } else {
            smallvec![mail, admin]
        };
        Ok(move |content| Configured {
            import: ZimbraImport {
                endpoints: RestEndpoints {
                    mail: self.mail_soap.clone(),
                    admin: self.plan.url.clone(),
                },
                account: address.as_str().to_owned(),
                token: Arc::clone(&token),
                content,
                include: Vec::new(),
                exclude: Vec::new(),
                exclude_special: Vec::new(),
                connections: REST_CONNECTIONS,
                source_change: SourceChange::Reject,
            }
            .into(),
            budgets: budgets.clone(),
        })
    }

    fn dav_imports(
        &self,
        address: &EmailAddress,
        cx: &Cx<'_>,
        access: &mut AccountAccess,
    ) -> Result<(), ConnectError> {
        let refused = || ConnectError::SourceUrl {
            field: MAIL_FIELD,
            url: self.mail_soap.as_str().into(),
        };
        let budgets: SmallVec<[(BudgetKey, BudgetLimits); 2]> =
            smallvec![origin(&self.mail_soap, MAIL_FIELD)?];
        let mut home = self.mail_soap.clone();
        home.path_segments_mut()
            .map_err(|()| refused())?
            .clear()
            .extend([DAV_ROOT, address.as_str(), ""]);
        let mut principal = self.mail_soap.clone();
        principal
            .path_segments_mut()
            .map_err(|()| refused())?
            .clear()
            .extend(PRINCIPALS)
            .extend([address.as_str(), ""]);
        let token = self.delegated(address, cx)?;
        let token = token.expose();
        let mut value = String::with_capacity(AUTH_COOKIE.len() + token.len());
        value.push_str(AUTH_COOKIE);
        value.push_str(token);
        let auth = Auth::Header {
            name: COOKIE.into(),
            value,
            user: address.as_str().to_owned(),
        };
        for kind in DAV_HOMES {
            access.imports.push(Configured {
                import: DavImport {
                    kind,
                    url: home.as_str().to_owned(),
                    auth: auth.clone(),
                    allow_cleartext: self.plan.cleartext == Cleartext::Allow,
                    dav_connections: DAV_CONNECTIONS,
                    multiget_batch: MULTIGET_BATCH,
                    source_change: SourceChange::Reject,
                    skip: &[],
                    principal: DavPrincipal::Fixed(principal.as_str().to_owned()),
                }
                .into(),
                budgets: budgets.clone(),
            });
        }
        Ok(())
    }

    fn delegated(&self, address: &EmailAddress, cx: &Cx<'_>) -> Result<Arc<Secret>, ConnectError> {
        let password = cx.secret(SecretSlot::MasterPassword, &self.plan.password)?;
        let session = cx.tokens.session(TokenKey::new(
            self.mail_soap.as_str(),
            &self.plan.admin,
            DELEGATE_SCOPE,
            Some(address.as_str()),
            CredentialDigest::secret(&password),
        ));
        let mut issued = Issued::Cached;
        let token = session.token(|| {
            issued = Issued::Fresh;
            self.delegate(address, cx)
        })?;
        if issued == Issued::Fresh || self.session(cx)?.validity(&token)? == Validity::Valid {
            return Ok(token);
        }
        session.invalidate(&token);
        session.token(|| self.delegate(address, cx))
    }

    fn delegate(
        &self,
        address: &EmailAddress,
        cx: &Cx<'_>,
    ) -> Result<(Secret, Option<Duration>), ConnectError> {
        let answer: Delegated = self.session(cx)?.call(
            DELEGATE_AUTH,
            &DelegateQuery {
                account: By {
                    by: BY_NAME,
                    value: address.as_str(),
                },
                duration: DELEGATED_SECONDS,
            },
            Route::Any,
        )?;
        let token = answer
            .tokens
            .into_iter()
            .next()
            .map(|token| token.value)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| unexpected(DELEGATE_AUTH, "no authToken"))?;
        let asked = DELEGATED_SECONDS * MILLIS;
        let granted = answer
            .lifetime
            .and_then(|raw| raw.get().parse::<u64>().ok())
            .unwrap_or(asked);
        if granted < asked {
            cx.logger.warn(format_args!(
                "{}: {SHORT_DELEGATION} {granted} ms granted, {DELEGATED_SECONDS} s asked",
                address.as_str()
            ));
        }
        Ok((
            Secret::from(token),
            Some(Duration::from_millis(granted / REUSE_SHARE)),
        ))
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let reason = match self.snapshot_of(account, cx)?.reach(&account.address) {
            Some((MailboxState::Present { .. }, Reach::Imap)) => {
                return self.mail().check(
                    Login::Master(&self.master),
                    account.address.as_str(),
                    cx,
                );
            }
            Some((
                MailboxState::Present { .. },
                Reach::Closed | Reach::ImapOff | Reach::UserImapOff,
            )) => {
                let folders = self.rest_folders(&account.address, cx)?;
                return Ok(AccessCheck {
                    login: LoginForm::Token,
                    inbox: folders.holds_inbox(),
                    folders: u32::try_from(folders.mailboxes().len()).unwrap_or(u32::MAX),
                    sieve: Access::No(Reason::NotConfigured),
                    dav: Access::No(Reason::NotProvided),
                    settings: Access::No(Reason::NotConfigured),
                });
            }
            Some(_) => NoMailReason::NoMailbox,
            None if holds_no_mailbox(account) => NoMailReason::NoMailbox,
            None => {
                return Err(ConnectError::UnknownAccount(
                    account.address.as_str().into(),
                ));
            }
        };
        Err(ConnectError::NoMailAccess {
            address: account.address.as_str().into(),
            reason,
        })
    }

    fn mountpoints(&self, address: &EmailAddress, cx: &Cx<'_>) -> Result<Vec<Regex>, ConnectError> {
        let soap = self.session(cx)?;
        let answer: FolderAnswer = soap.call(
            GET_FOLDER,
            &NoArguments {},
            Route::Account(address.as_str()),
        )?;
        answer
            .links()
            .map(|link| mountpoint_pattern(&link.path))
            .collect()
    }

    pub fn credential(&self, account: &Principal, cx: &Cx<'_>) -> Result<Credential, ConnectError> {
        let Some(host) = cx.host else {
            return Ok(Credential::None);
        };
        let directory = self.snapshot_of(account, cx)?;
        match directory.reach(&account.address) {
            Some(_)
                if matches!(account.kind, PrincipalKind::Resource { .. })
                    || directory.is_resource(&account.address) =>
            {
                return Ok(Credential::None);
            }
            Some(_) => {}
            None if holds_no_mailbox(account) => return Ok(Credential::None),
            None => {
                return Err(ConnectError::UnknownAccount(
                    account.address.as_str().into(),
                ));
            }
        }
        let domain = account.address.domain();
        let mut read = self.hashes.lock().unwrap_or_else(PoisonError::into_inner);
        let hashes = match read.entry(domain.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let query = HostCommand::Zmprov(ZmprovQuery::Accounts(domain));
                let loaded = match host.run(&query, cx.cancel) {
                    Ok(output) => Ok(Hashes::parse(&Zeroizing::new(output), domain)),
                    Err(error @ HostError::Cancelled { .. }) => return Err(error.into()),
                    Err(error) => {
                        cx.logger
                            .warn(format_args!("{HASHES_UNREAD} {domain}: {error}"));
                        Err(error.to_string().into())
                    }
                };
                entry.insert(loaded)
            }
        };
        match hashes.as_ref().map(|hashes| hashes.get(&account.address)) {
            Ok(None) => Ok(Credential::None),
            Ok(Some(HashEntry::Hash(hash))) => Ok(Credential::Hash(hash.clone())),
            Ok(Some(HashEntry::Ambiguous)) => Err(ConnectError::HashUnread {
                domain: domain.as_str().into(),
                reason: HASH_AMBIGUOUS.into(),
            }),
            Err(reason) => Err(ConnectError::HashUnread {
                domain: domain.as_str().into(),
                reason: reason.clone(),
            }),
        }
    }
}
