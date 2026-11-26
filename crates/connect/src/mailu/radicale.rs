/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{Display, Write};
use std::net::IpAddr;

use smallvec::{SmallVec, smallvec};
use url::{Host, Url};
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::dav::discover::DavPrincipal;
use vandelay_engine::import::dav::{DavImport, DavKindArg};
use vandelay_engine::net::auth::Auth;
use vandelay_engine::net::budget::{BudgetKey, BudgetLimits};
use vandelay_engine::sync::cancel::Cancel;
use vandelay_stalwart::provision::desired::EmailAddress;

use super::error::MailuError;
use crate::error::ConnectError;
use crate::host::{HostAccess, HostCommand, HostError};
use crate::model::{Access, AccountAccess, Configured, Loss, Reason};
use crate::plan::Cleartext;

pub const REMOTE_USER: &str = "X-Remote-User";
pub const COLLECTION_ROOT: &str = "/data/collection-root";
pub const LIST_SCRIPT: &str = r#"test -d "$1" || exit 3; exec ls -1A -- "$1""#;
pub const WEBDAV_FILTER: &str = "label=com.docker.compose.service=webdav";
pub const NETWORKS_FORMAT: &str =
    "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{.GlobalIPv6Address}} {{end}}";
const NO_ROOT_EXIT: i32 = 3;
const SHELL: &str = "sh";
const FIELD: &str = "radicale";
const CONTAINER_ID_LEN: usize = 64;
const HOMES: [DavKindArg; 2] = [DavKindArg::Caldav, DavKindArg::Carddav];
const DAV_CONNECTIONS: usize = 4;
const MULTIGET_BATCH: usize = 50;

#[derive(Debug, Clone, Copy)]
pub struct Radicale<'a> {
    url: &'a Url,
    cleartext: Cleartext,
}

impl<'a> Radicale<'a> {
    pub fn new(url: &'a Url, cleartext: Cleartext) -> Radicale<'a> {
        Radicale { url, cleartext }
    }

    fn refused(&self) -> ConnectError {
        ConnectError::SourceUrl {
            field: FIELD,
            url: self.url.as_str().into(),
        }
    }

    pub fn validate(&self) -> Result<(), ConnectError> {
        if !self.url.username().is_empty() || self.url.password().is_some() {
            return Err(ConnectError::UrlCredentials(FIELD));
        }
        if self.url.host_str().is_none() {
            return Err(self.refused());
        }
        match (self.url.scheme(), self.cleartext) {
            ("https", _) | ("http", Cleartext::Allow) => Ok(()),
            ("http", Cleartext::Forbid) => {
                Err(MailuError::Cleartext(self.url.as_str().into()).into())
            }
            _ => Err(self.refused()),
        }
    }

    pub fn home(&self, address: &EmailAddress) -> Result<Url, ConnectError> {
        let mut home = self.url.clone();
        home.set_query(None);
        home.set_fragment(None);
        home.path_segments_mut()
            .map_err(|()| self.refused())?
            .pop_if_empty()
            .push(address.as_str())
            .push("");
        Ok(home)
    }

    pub fn serves(&self, networks: &[u8]) -> bool {
        let wanted = match self.url.host() {
            Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
            Some(Host::Domain(_)) | None => return false,
        };
        words(networks)
            .filter_map(|word| str::from_utf8(word).ok()?.parse::<IpAddr>().ok())
            .any(|ip| ip == wanted)
    }

    pub fn owner(
        &self,
        address: &EmailAddress,
        host: &HostAccess,
        cancel: &Cancel,
    ) -> Result<Owner, ConnectError> {
        let output = host.run(
            &HostCommand::Docker(&[
                "ps",
                "--no-trunc",
                "--filter",
                "status=running",
                "--filter",
                WEBDAV_FILTER,
                "--format",
                "{{.ID}}",
            ]),
            cancel,
        )?;
        let id = container_id(&output)?;
        let networks = host.run(
            &HostCommand::Docker(&["inspect", "--format", NETWORKS_FORMAT, id]),
            cancel,
        )?;
        if !self.serves(&networks) {
            let mut addresses = String::new();
            for word in words(&networks) {
                if !addresses.is_empty() {
                    addresses.push_str(", ");
                }
                addresses.push_str(&String::from_utf8_lossy(word));
            }
            return Err(MailuError::Foreign {
                host: self.url.host_str().unwrap_or_default().into(),
                addresses: addresses.into(),
            }
            .into());
        }
        match host.run(
            &HostCommand::Docker(&["exec", id, SHELL, "-c", LIST_SCRIPT, SHELL, COLLECTION_ROOT]),
            cancel,
        ) {
            Ok(listing) => Ok(Owner::of(&listing, address)),
            Err(HostError::Failed { status, .. }) if status.code() == Some(NO_ROOT_EXIT) => {
                Ok(Owner::NoRoot)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn imports(
        &self,
        address: &EmailAddress,
        access: &mut AccountAccess,
    ) -> Result<(), ConnectError> {
        let home = self.home(address)?;
        let (Some(host), Some(port)) = (home.host_str(), home.port_or_known_default()) else {
            return Err(self.refused());
        };
        let budgets: SmallVec<[(BudgetKey, BudgetLimits); 2]> = smallvec![(
            BudgetKey::origin(home.scheme(), host, port),
            BudgetLimits::default(),
        )];
        let auth = Auth::Header {
            name: REMOTE_USER.into(),
            value: address.as_str().to_owned(),
            user: address.as_str().to_owned(),
        };
        for kind in HOMES {
            access.imports.push(Configured {
                import: DavImport {
                    kind,
                    url: home.as_str().to_owned(),
                    auth: auth.clone(),
                    allow_cleartext: self.cleartext == Cleartext::Allow,
                    dav_connections: DAV_CONNECTIONS,
                    multiget_batch: MULTIGET_BATCH,
                    source_change: SourceChange::Reject,
                    skip: &[],
                    principal: DavPrincipal::Fixed(home.as_str().to_owned()),
                }
                .into(),
                budgets: budgets.clone(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    Listed,
    Absent,
    CaseOnly(Box<str>),
    NoRoot,
}

impl Owner {
    pub fn of(listing: &[u8], address: &EmailAddress) -> Owner {
        let wanted = address.as_str().as_bytes();
        let mut case = None;
        for name in listing.split(|byte| *byte == b'\n') {
            if name == wanted {
                return Owner::Listed;
            }
            if case.is_none() && name.eq_ignore_ascii_case(wanted) {
                case = Some(String::from_utf8_lossy(name).into());
            }
        }
        case.map_or(Owner::Absent, Owner::CaseOnly)
    }

    fn reason(&self, address: &EmailAddress) -> Option<String> {
        let mut reason = String::new();
        match self {
            Owner::Listed | Owner::Absent => return None,
            Owner::CaseOnly(name) => {
                let _ = write!(
                    reason,
                    "Radicale's owner directory is {name:?}, which differs from {address} only in case; a read as {address} would create a second, empty principal on the source"
                );
            }
            Owner::NoRoot => {
                let _ = write!(
                    reason,
                    "{COLLECTION_ROOT} does not exist in the webdav container, so the users who have collections cannot be listed"
                );
            }
        }
        Some(reason)
    }

    pub fn loss(&self, address: &EmailAddress) -> Option<Loss> {
        self.reason(address).map(|reason| loss(address, reason))
    }

    pub fn access(&self, address: &EmailAddress) -> Access {
        match self {
            Owner::Listed => Access::Untested,
            Owner::Absent => Access::No(Reason::NotProvided),
            Owner::CaseOnly(_) | Owner::NoRoot => Access::No(Reason::Failed(
                self.reason(address).unwrap_or_default().into(),
            )),
        }
    }
}

fn words(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty())
}

pub fn container_id(output: &[u8]) -> Result<&str, MailuError> {
    let mut lines = output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty());
    let id = match (lines.next(), lines.count()) {
        (Some(id), 0) => id,
        (first, rest) => {
            return Err(MailuError::Container(usize::from(first.is_some()) + rest));
        }
    };
    if id.len() != CONTAINER_ID_LEN || !id.iter().all(u8::is_ascii_hexdigit) {
        return Err(MailuError::ContainerId);
    }
    str::from_utf8(id).map_err(|_| MailuError::ContainerId)
}

pub fn loss(address: &EmailAddress, reason: impl Display) -> Loss {
    Loss::item(format_args!(
        "Radicale calendars and contacts of {address} are not migrated: {reason}"
    ))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/mailu/radicale/tests.rs"]
mod tests;
