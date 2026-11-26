/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Display, Write};
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use smallvec::{SmallVec, smallvec};
use url::Url;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::dav::client::{DavClient, DavHttpResponse};
use vandelay_engine::dav::discover::{DavPrincipal, Discovery, DiscoveryError, ForeignCollection};
use vandelay_engine::dav::error::DavError;
use vandelay_engine::dav::retry::DavOutcome;
use vandelay_engine::dav::xml::Propfind;
use vandelay_engine::error::Error;
use vandelay_engine::import::dav::{DavImport, DavKindArg};
use vandelay_engine::net::auth::Auth;
use vandelay_engine::net::budget::{BudgetKey, BudgetLimits};
use vandelay_engine::net::http::LoggedUrl;
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_stalwart::provision::desired::EmailAddress;

mod error;
mod grant;

use crate::error::ConnectError;
use crate::model::{AccountAccess, Configured, Cx, Loss};
use crate::plan::{SecretRef, SecretSlot};
pub use error::SogoError;
use grant::{Grant, same_principal};

pub const NOT_CONFIGURED: &str =
    "the plan names no SOGo superuser (an existing mailbox listed in SOGoSuperUsernames)";
const UNSAFE_ADDRESS: &str = "its address holds a character that cannot be used in a SOGo DAV path";
const UNRESOLVED: &str = "SOGo does not resolve this mailbox to one of its users, so its calendars and contacts cannot be read through SOGo";
const DAV_PATH: &str = "SOGo/dav/";
const PERSONAL_CALENDAR: &str = "Calendar/personal/";
const HOMES: [(DavKindArg, &str, &str); 2] = [
    (DavKindArg::Caldav, "Calendar/", "calendars"),
    (DavKindArg::Carddav, "Contacts/", "contacts"),
];
const DAV_CONNECTIONS: usize = 4;
const MULTIGET_BATCH: usize = 50;
const RETRIES: u32 = 3;
const GRANT: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:propfind xmlns:d=\"DAV:\"><d:prop><d:owner/><d:current-user-privilege-set/></d:prop></d:propfind>";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SogoPlan {
    pub user: EmailAddress,
    pub password: SecretRef,
}

impl SogoPlan {
    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.password.resolve_paths(project_root);
    }
}

enum Reach {
    Superuser,
    Refused(DavError),
    NotSuperuser(Box<str>),
    Unknown(Option<String>),
}

pub struct Sogo {
    system: &'static str,
    user: EmailAddress,
    password: SecretRef,
    base: Url,
    refused: OnceLock<Box<str>>,
}

impl Sogo {
    pub fn new(
        system: &'static str,
        user: &EmailAddress,
        password: &SecretRef,
        origin: &Url,
    ) -> Sogo {
        let mut base = origin.clone();
        let mut path = String::with_capacity(origin.path().len() + 1 + DAV_PATH.len());
        path.push_str(origin.path().trim_end_matches('/'));
        path.push('/');
        path.push_str(DAV_PATH);
        base.set_path(&path);
        base.set_query(None);
        base.set_fragment(None);
        Sogo {
            system,
            user: user.clone(),
            password: password.clone(),
            base,
            refused: OnceLock::new(),
        }
    }

    pub fn access(
        &self,
        address: &EmailAddress,
        cx: &Cx<'_>,
        access: &mut AccountAccess,
    ) -> Result<(), ConnectError> {
        if address
            .as_str()
            .bytes()
            .any(|byte| matches!(byte, b'/' | b'\\' | b'%' | b'?' | b'#'))
        {
            access.losses.push(loss(address, UNSAFE_ADDRESS));
            return Ok(());
        }
        let error = match self.refused.get() {
            Some(error) => error,
            None => {
                let auth = match self.auth(cx) {
                    Ok(auth) => auth,
                    Err(ConnectError::Secret(reason)) => {
                        access.losses.push(loss(
                            address,
                            format_args!(
                                "the password of the SOGo superuser {} was not provided ({reason})",
                                self.user
                            ),
                        ));
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
                let client = Sogo::client(auth.clone(), cx);
                let reach = match self.reach(&client, address.as_str())? {
                    Reach::Refused(DavError::Auth(reason)) => {
                        self.own_principal(&client, cx, reason)?
                    }
                    reach => reach,
                };
                match reach {
                    Reach::Superuser => {
                        return self.imports(&client, address, &auth, access);
                    }
                    Reach::Refused(error) => self.refused.get_or_init(|| error.to_string().into()),
                    Reach::NotSuperuser(reason) => {
                        access.losses.push(loss(
                            address,
                            format_args!(
                                "{} is not listed in SOGoSuperUsernames ({reason})",
                                self.user
                            ),
                        ));
                        return Ok(());
                    }
                    Reach::Unknown(owner) => {
                        cx.logger.info(format_args!(
                            "SOGo answered for the personal calendar of {address} with the owner {}",
                            owner.as_deref().unwrap_or("nobody")
                        ));
                        access.losses.push(loss(address, UNRESOLVED));
                        return Ok(());
                    }
                }
            }
        };
        access.losses.push(loss(
            address,
            format_args!(
                "SOGo refused the superuser {} ({error}); no further SOGo sign-in is tried in this run",
                self.user
            ),
        ));
        Ok(())
    }

    pub fn check(&self, cx: &Cx<'_>) -> Result<(), ConnectError> {
        if let Some(reason) = self.refused.get() {
            return Err(self.refusal(reason));
        }
        let client = Sogo::client(self.auth(cx)?, cx);
        match self.sign_in(&client, cx) {
            Ok(_) => Ok(()),
            Err(error @ (DavError::Auth(_) | DavError::Refused(_))) => {
                Err(self.refusal(self.refused.get_or_init(|| error.to_string().into())))
            }
            Err(error) => Err(Error::from(error).into()),
        }
    }

    fn sign_in(&self, client: &DavClient, cx: &Cx<'_>) -> Result<DavHttpResponse, DavError> {
        let signed = client.propfind(self.base.as_str(), 0, Propfind::CurrentUserPrincipal.body());
        if let Err(DavError::Auth(_)) = signed {
            (cx.refused)(SecretSlot::AccountPassword(&self.user));
        }
        signed
    }

    fn own_principal(
        &self,
        client: &DavClient,
        cx: &Cx<'_>,
        reason: String,
    ) -> Result<Reach, ConnectError> {
        match self.sign_in(client, cx) {
            Ok(_) => {
                let mut text = String::new();
                let _ = write!(text, "SOGo refused its personal calendar ({reason})");
                Ok(Reach::NotSuperuser(text.into()))
            }
            Err(error @ (DavError::Auth(_) | DavError::Refused(_))) => Ok(Reach::Refused(error)),
            Err(error @ DavError::Cancelled(_)) => Err(Error::from(error).into()),
            Err(_) => Ok(Reach::Refused(DavError::Auth(reason))),
        }
    }

    fn refusal(&self, reason: &str) -> ConnectError {
        self.error(SogoError::Refused {
            user: self.user.as_str().into(),
            reason: reason.into(),
        })
    }

    fn error(&self, error: SogoError) -> ConnectError {
        ConnectError::Sogo {
            system: self.system,
            error,
        }
    }

    fn url(&self, address: &str, rest: &str) -> String {
        let base = self.base.as_str();
        let mut url = String::with_capacity(base.len() + address.len() + 1 + rest.len());
        url.push_str(base);
        url.push_str(address);
        url.push('/');
        url.push_str(rest);
        url
    }

    fn auth(&self, cx: &Cx<'_>) -> Result<Auth, ConnectError> {
        let password = cx.secret(SecretSlot::AccountPassword(&self.user), &self.password)?;
        Ok(Auth::Basic {
            user: self.user.as_str().to_owned(),
            password: password.expose().to_owned(),
        })
    }

    fn client(auth: Auth, cx: &Cx<'_>) -> DavClient {
        DavClient::new(auth, cx.client_options(RetryPolicy::new(RETRIES)))
    }

    fn reach(&self, client: &DavClient, address: &str) -> Result<Reach, ConnectError> {
        let url = self.url(address, PERSONAL_CALENDAR);
        let status = match client.propfind(&url, 0, GRANT) {
            Ok(response) if !DavOutcome::is_gone(response.status) => {
                return self.grant(address, &response.body);
            }
            Ok(DavHttpResponse { status, .. }) => status,
            Err(DavError::HttpStatus { status, .. }) if status < 500 => status,
            Err(error @ (DavError::Auth(_) | DavError::Refused(_))) => {
                return Ok(Reach::Refused(error));
            }
            Err(error) => return Err(Error::from(error).into()),
        };
        let mut reason = String::new();
        let _ = write!(
            reason,
            "SOGo answered HTTP {status} for its personal calendar"
        );
        Ok(Reach::NotSuperuser(reason.into()))
    }

    fn grant(&self, address: &str, body: &[u8]) -> Result<Reach, ConnectError> {
        let grant = Grant::parse(body)
            .map_err(|error| self.error(SogoError::Answer(error.to_string().into())))?;
        let principal = self.url(address, "");
        if !grant
            .owner
            .as_deref()
            .is_some_and(|owner| same_principal(&principal, owner))
        {
            return Ok(Reach::Unknown(grant.owner));
        }
        if !grant.all {
            return Ok(Reach::NotSuperuser(
                "it lacks full rights on the personal calendar".into(),
            ));
        }
        Ok(Reach::Superuser)
    }

    fn imports(
        &self,
        client: &DavClient,
        address: &EmailAddress,
        auth: &Auth,
        access: &mut AccountAccess,
    ) -> Result<(), ConnectError> {
        let (Some(host), Some(port)) = (self.base.host_str(), self.base.port_or_known_default())
        else {
            return Err(ConnectError::SourceUrl {
                field: "url",
                url: self.base.as_str().into(),
            });
        };
        let budgets: SmallVec<[(BudgetKey, BudgetLimits); 2]> = smallvec![(
            BudgetKey::origin(self.base.scheme(), host, port),
            BudgetLimits::default(),
        )];
        let principal = self.url(address.as_str(), "");
        for (kind, home, what) in HOMES {
            let home = self.url(address.as_str(), home);
            let discovery = match Discovery::fixed(client, kind.kind(), &home, &principal) {
                Ok(discovery) => discovery,
                Err(DiscoveryError::Transport(DavError::HttpStatus { status, .. }))
                    if status < 500 =>
                {
                    access.losses.push(surface_loss(
                        what,
                        address,
                        format_args!("SOGo answered HTTP {status} for {}", LoggedUrl(&home)),
                    ));
                    continue;
                }
                Err(DiscoveryError::NotFound { .. }) => {
                    access.losses.push(surface_loss(
                        what,
                        address,
                        format_args!("SOGo has no {}", LoggedUrl(&home)),
                    ));
                    continue;
                }
                Err(error) => return Err(Error::from(error).into()),
            };
            access.losses.extend(
                discovery
                    .foreign
                    .iter()
                    .map(|foreign| Foreign { address, foreign }.loss()),
            );
            access.imports.push(Configured {
                import: DavImport {
                    kind,
                    url: home,
                    auth: auth.clone(),
                    allow_cleartext: false,
                    dav_connections: DAV_CONNECTIONS,
                    multiget_batch: MULTIGET_BATCH,
                    source_change: SourceChange::Reject,
                    skip: &[],
                    principal: DavPrincipal::Fixed(principal.clone()),
                }
                .into(),
                budgets: budgets.clone(),
            });
        }
        Ok(())
    }
}

pub fn loss(address: &EmailAddress, reason: impl Display) -> Loss {
    surface_loss("calendars and contacts", address, reason)
}

fn surface_loss(what: &str, address: &EmailAddress, reason: impl Display) -> Loss {
    Loss::item(format_args!(
        "SOGo {what} of {address} are not migrated: {reason}"
    ))
}

struct Foreign<'a> {
    address: &'a EmailAddress,
    foreign: &'a ForeignCollection,
}

impl Foreign<'_> {
    fn loss(&self) -> Loss {
        Loss::item(format_args!("{self}"))
    }
}

impl Display for Foreign<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.foreign.owner {
            Some(owner) => write!(
                f,
                "the SOGo folder {} in the home of {} belongs to {owner} (a subscription or share); it is not migrated under {}",
                self.foreign.href.as_str(),
                self.address,
                self.address
            ),
            None => write!(
                f,
                "the SOGo folder {} in the home of {} reports no owner; it is not migrated",
                self.foreign.href.as_str(),
                self.address
            ),
        }
    }
}
