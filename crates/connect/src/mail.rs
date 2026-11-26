/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::num::NonZeroU16;

use smallvec::{SmallVec, smallvec};
use url::Url;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::imap::automap::Automap;
use vandelay_engine::imap::client::ImapClient;
use vandelay_engine::imap::command::Command;
use vandelay_engine::imap::error::ImapError;
use vandelay_engine::imap::response::Untagged;
use vandelay_engine::imap::session::{Compress, IMAP, ImapSession};
use vandelay_engine::import::imap::{
    DeletedMessages, FolderScope, ImapImport, MimeKeywords, NamespacePrefixes, Namespaces,
    SaslAuth, SaslCredential,
};
use vandelay_engine::import::managesieve::ManageSieveImport;
use vandelay_engine::managesieve::session::{SIEVE, SieveSession};
use vandelay_engine::net::budget::{BudgetKey, BudgetLimits};
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::net::stream::{ConnectMode, Connector, Endpoint, Scheme, UrlTls};
use vandelay_engine::net::token::{Secret, TokenSource};
use vandelay_stalwart::provision::desired::EmailAddress;

use crate::error::ConnectError;
use crate::model::{
    Access, AccessCheck, AccountAccess, Configured, Cx, LoginForm, Loss, LossKind, Method,
    Principal, Reason,
};
use crate::plan::{Cleartext, MasterForm, MasterUser, SecretRef, SecretSlot};

pub const FETCH_BATCH: usize = 256;
pub const IMAP_CONNECTIONS: usize = 4;
const CHECK_RETRIES: u32 = 1;
const LIST_ALL: &[&str] = &["*"];
const INBOX: &str = "INBOX";
const PASSWORDLESS: &str = "passwordless";
const NO_NAMESPACE_LIST: &str = "no namespace list returned";
const DISABLED_MAILBOX: &str = "the mailbox was disabled on the source when vandelay read it, so that attempt copied no mail and no Sieve scripts from it; what an earlier attempt copied stays; enable it on the source and run again to copy the rest";
const DISABLED_SINCE_DISCOVERY: &str = "the mailbox was disabled on the source after discovery, so that attempt copied no mail and no Sieve scripts from it; what an earlier attempt copied stays; enable it on the source and run again to copy the rest";

pub struct MailAccess<'p> {
    pub imap: &'p Url,
    pub sieve: Option<&'p Url>,
    pub master: Option<&'p MasterUser>,
    pub cleartext: Cleartext,
    pub host_connections: Option<NonZeroU16>,
}

pub enum Login<'a> {
    Master(&'a MasterUser),
    Own {
        password: &'a SecretRef,
        address: &'a EmailAddress,
    },
    Bearer(&'a TokenSource),
    Passwordless,
}

impl<'a> Login<'a> {
    pub fn choose(
        master: Option<&'a MasterUser>,
        password: Option<&'a SecretRef>,
        address: &'a EmailAddress,
    ) -> Result<Login<'a>, ConnectError> {
        match (master, password) {
            (Some(master), _) => Ok(Login::Master(master)),
            (None, Some(password)) => Ok(Login::Own { password, address }),
            (None, None) => Err(ConnectError::NoCredential(address.as_str().into())),
        }
    }

    pub(crate) fn form(&self) -> LoginForm {
        match self {
            Login::Master(MasterUser {
                form: MasterForm::Separator(separator),
                ..
            }) => LoginForm::MasterSeparator(*separator),
            Login::Master(_) => LoginForm::MasterAuthzid,
            Login::Own { .. } => LoginForm::Own,
            Login::Bearer(_) => LoginForm::Token,
            Login::Passwordless => LoginForm::Passwordless,
        }
    }

    pub(crate) fn disabled_check(&self, account: &Principal) -> Result<AccessCheck, ConnectError> {
        if account.disabled_since_discovery() {
            return Err(ConnectError::DisabledSinceDiscovery(
                account.address.as_str().into(),
            ));
        }
        Ok(AccessCheck {
            login: self.form(),
            inbox: false,
            folders: 0,
            sieve: Access::No(Reason::NotProvided),
            dav: Access::No(Reason::NotProvided),
            settings: Access::No(Reason::NotProvided),
        })
    }

    pub(crate) fn sasl(&self, user: &str, cx: &Cx<'_>) -> Result<SaslAuth, ConnectError> {
        match self {
            Login::Master(master) => {
                let password = cx.secret(SecretSlot::MasterPassword, &master.password)?;
                Ok(match master.form {
                    MasterForm::Separator(separator) => {
                        if let Some(login) = [user, &*master.name]
                            .into_iter()
                            .find(|login| login.contains(separator))
                        {
                            return Err(ConnectError::SeparatorInLogin {
                                login: login.into(),
                                separator,
                            });
                        }
                        let mut login = String::with_capacity(user.len() + 1 + master.name.len());
                        login.push_str(user);
                        login.push(separator);
                        login.push_str(&master.name);
                        SaslAuth::Basic {
                            user: login,
                            password,
                        }
                    }
                    MasterForm::Authzid => SaslAuth::Proxy {
                        authzid: user.to_owned(),
                        authcid: master.name.to_string(),
                        password,
                    },
                })
            }
            Login::Own { password, address } => Ok(SaslAuth::Basic {
                user: user.to_owned(),
                password: cx.secret(SecretSlot::AccountPassword(address), password)?,
            }),
            Login::Bearer(token) => Ok(SaslAuth::Bearer {
                user: user.to_owned(),
                token: (*token).clone(),
            }),
            Login::Passwordless => Ok(SaslAuth::Basic {
                user: user.to_owned(),
                password: Secret::from(PASSWORDLESS.to_owned()),
            }),
        }
    }
}

impl<'p> MailAccess<'p> {
    pub fn validate(&self) -> Result<(), ConnectError> {
        Endpoint::parse(self.imap.as_str(), &IMAP)?;
        if let Some(sieve) = self.sieve {
            Endpoint::parse(sieve.as_str(), &SIEVE)?;
        }
        for (field, url) in [("imap", Some(self.imap)), ("sieve", self.sieve)] {
            if url.is_some_and(|url| !url.username().is_empty() || url.password().is_some()) {
                return Err(ConnectError::UrlCredentials(field));
            }
        }
        Ok(())
    }

    pub fn mail_method(&self) -> Method {
        match self.master {
            Some(_) => Method::ImapMaster,
            None => Method::Imap,
        }
    }

    pub fn sieve_method(&self) -> Method {
        match self.master {
            Some(_) => Method::ManageSieveMaster,
            None => Method::ManageSieve,
        }
    }

    pub fn probe_imap(&self, cx: &Cx<'_>) -> Access {
        let attempt = Endpoint::parse(self.imap.as_str(), &IMAP).and_then(|endpoint| {
            let connector = Connector::new(&cx.tls).map_err(Error::connection)?;
            let mode = match (endpoint.tls, self.cleartext) {
                (UrlTls::Implicit, _) => ConnectMode::ImplicitTls,
                (UrlTls::Negotiated, Cleartext::Allow) => ConnectMode::Plain,
                (UrlTls::Negotiated, Cleartext::Forbid) => ConnectMode::StartTls,
            };
            ImapClient::connect(
                &connector,
                &endpoint.host,
                endpoint.port,
                mode,
                cx.logger.clone(),
            )
            .and_then(|mut client| client.logout())
            .map_err(Error::connection)
        });
        match attempt {
            Ok(()) => Access::Yes(self.mail_method()),
            Err(err) => Access::failed(err),
        }
    }

    pub fn imports(
        &self,
        login: Login<'_>,
        user: &str,
        cx: &Cx<'_>,
    ) -> Result<SmallVec<[Configured; 4]>, ConnectError> {
        let mut imports = SmallVec::new();
        imports.push(Configured {
            import: self
                .imap_import(SaslCredential::Direct(login.sasl(user, cx)?))
                .into(),
            budgets: self.host_budget(self.imap, &IMAP)?,
        });
        imports.extend(self.sieve_import(&login, user, cx)?);
        Ok(imports)
    }

    pub fn sieve_import(
        &self,
        login: &Login<'_>,
        user: &str,
        cx: &Cx<'_>,
    ) -> Result<Option<Configured>, ConnectError> {
        let Some(sieve) = self.sieve else {
            return Ok(None);
        };
        Ok(Some(Configured {
            import: ManageSieveImport {
                url: sieve.to_string(),
                auth: login.sasl(user, cx)?,
                cleartext: self.cleartext.into(),
                source_change: SourceChange::Reject,
            }
            .into(),
            budgets: self.host_budget(sieve, &SIEVE)?,
        }))
    }

    pub fn imap_import(&self, auth: SaslCredential) -> ImapImport {
        ImapImport {
            url: self.imap.to_string(),
            auth,
            cleartext: self.cleartext.into(),
            compress: Compress::Off,
            include: Vec::new(),
            exclude: Vec::new(),
            exclude_special: Vec::new(),
            folder: Vec::new(),
            scope: FolderScope::All,
            namespaces: Namespaces::Personal,
            automap: Automap::Enabled,
            deleted: DeletedMessages::Skip,
            mime_keywords: MimeKeywords::Skip,
            fetch_batch: FETCH_BATCH,
            imap_connections: IMAP_CONNECTIONS,
            source_change: SourceChange::Reject,
        }
    }

    pub fn check(
        &self,
        login: Login<'_>,
        user: &str,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let connector = Connector::new(&cx.tls).map_err(Error::connection)?;
        let endpoint = Endpoint::parse(self.imap.as_str(), &IMAP)?;
        let session = ImapSession::new(
            connector,
            endpoint,
            self.cleartext.into(),
            login.sasl(user, cx)?,
            Compress::Off,
            cx.client_options(RetryPolicy::new(CHECK_RETRIES)),
        );
        let (mut client, _) = session.open()?;
        let prefixes = namespace_prefixes(&mut client)?;
        let listed = client
            .run_collect(&Command::List {
                reference: "",
                patterns: LIST_ALL,
                selection: &[],
                returns: &[],
            })
            .map_err(Error::connection)?;
        let mut inbox = false;
        let mut folders = 0u32;
        for (attributes, name) in listed.untagged.iter().filter_map(|u| match u {
            Untagged::List {
                attributes, name, ..
            } => Some((attributes, name)),
            _ => None,
        }) {
            if attributes.iter().any(|attribute| unselectable(attribute))
                || !Namespaces::Personal.keeps(name, &prefixes)
            {
                continue;
            }
            inbox |= name.eq_ignore_ascii_case(INBOX);
            folders = folders.saturating_add(1);
        }
        let _ = client.logout();
        Ok(AccessCheck {
            login: login.form(),
            inbox,
            folders,
            sieve: self.check_sieve(&login, user, cx),
            dav: Access::No(Reason::NotProvided),
            settings: match self.sieve {
                Some(_) => Access::Untested,
                None => Access::No(Reason::NotConfigured),
            },
        })
    }

    pub(crate) fn host_budget(
        &self,
        url: &Url,
        scheme: &Scheme,
    ) -> Result<SmallVec<[(BudgetKey, BudgetLimits); 2]>, ConnectError> {
        let endpoint = Endpoint::parse(url.as_str(), scheme)?;
        let mut limits = BudgetLimits::default();
        if let Some(connections) = self.host_connections {
            limits.connections = u64::from(connections.get());
        }
        Ok(smallvec![(
            BudgetKey::origin(url.scheme(), &endpoint.host, endpoint.port),
            limits,
        )])
    }

    fn check_sieve(&self, login: &Login<'_>, user: &str, cx: &Cx<'_>) -> Access {
        let Some(sieve) = self.sieve else {
            return Access::No(Reason::NotConfigured);
        };
        let attempt = || -> Result<(), ConnectError> {
            let connector = Connector::new(&cx.tls).map_err(Error::connection)?;
            let endpoint = Endpoint::parse(sieve.as_str(), &SIEVE)?;
            let session = SieveSession::new(
                connector,
                endpoint,
                self.cleartext.into(),
                login.sasl(user, cx)?,
                cx.client_options(RetryPolicy::new(CHECK_RETRIES)),
            );
            let mut client = session.open()?;
            client.listscripts().map_err(Error::connection)?;
            client.logout();
            Ok(())
        };
        match attempt() {
            Ok(()) => Access::Yes(self.sieve_method()),
            Err(err) => Access::failed(err),
        }
    }
}

impl AccountAccess {
    pub(crate) fn disabled(account: &Principal) -> AccountAccess {
        let detail = if account.disabled_since_discovery() {
            DISABLED_SINCE_DISCOVERY
        } else {
            DISABLED_MAILBOX
        };
        AccountAccess {
            imports: SmallVec::new(),
            losses: vec![Loss {
                kind: LossKind::Item,
                detail: detail.into(),
            }],
        }
    }
}

fn unselectable(attribute: &str) -> bool {
    hashify::set_ignore_case!(attribute.as_bytes(), "\\Noselect", "\\NonExistent")
}

fn namespace_prefixes(client: &mut ImapClient) -> Result<NamespacePrefixes, ConnectError> {
    if !client.supports_namespace() {
        return Ok(NamespacePrefixes::default());
    }
    let response = client
        .run_collect(&Command::Namespace)
        .map_err(|error| match error {
            ImapError::No(_) | ImapError::Bad(_) => {
                ConnectError::Namespace(error.to_string().into())
            }
            ImapError::Cancelled(_) => Error::Cancelled.into(),
            error => Error::connection(error).into(),
        })?;
    NamespacePrefixes::from_untagged(response.untagged)
        .ok_or_else(|| ConnectError::Namespace(NO_NAMESPACE_LIST.into()))
}
