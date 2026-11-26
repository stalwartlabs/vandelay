/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;
use std::path::Path;
use std::str;

use vandelay_engine::logging::Counted;
use vandelay_engine::sync::cancel::Cancel;

use super::lines;
use crate::error::ConnectError;
use crate::host::{Absence, HostAccess, HostCommand, HostError};
use crate::model::Loss;

const ACL_PLUGIN: &str = "plugin/acl";
const ACL_DRIVER: &str = "acl_driver";
const VARIABLE: [char; 2] = ['%', '~'];
const SHARED_DICT: &str = "plugin/acl_shared_dict";
const VALUE_ONLY: &str = "-h";
const FILE_DICT: &str = "file:";
const SHARED_BOXES: &[u8] = b"shared/shared-boxes/";
const ANYONE: &str = "anyone";
const USER: &str = "user/";
const GROUP: &str = "group/";
const ESCAPE: u8 = 1;
const NOT_MIGRATED: &str = "folder sharing is not migrated, so share them again on the target";
const NO_HOST: &str = "no host access is configured";

enum Stop {
    Unlisted(String),
    Cancelled(ConnectError),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Member {
    Anyone,
    User(Box<str>),
    Group(Box<str>),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Share {
    owner: Box<str>,
    member: Member,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Listing {
    shares: Vec<Share>,
    unreadable: u64,
}

impl fmt::Display for Member {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Member::Anyone => f.write_str("every user"),
            Member::User(user) => f.write_str(user),
            Member::Group(group) => write!(f, "the group {group}"),
        }
    }
}

impl Listing {
    fn parse(data: &[u8]) -> Listing {
        let mut listing = Listing::default();
        let mut rows = lines(data).map(|(_, line)| line);
        while let (Some(key), Some(_)) = (rows.next(), rows.next()) {
            let Some(key) = key.strip_prefix(SHARED_BOXES) else {
                continue;
            };
            match Share::parse(key) {
                Some(share) => listing.shares.push(share),
                None => listing.unreadable += 1,
            }
        }
        listing.shares.sort_unstable();
        listing.shares.dedup();
        listing
    }
}

impl Share {
    fn parse(key: &[u8]) -> Option<Share> {
        let key = unescape(key)?;
        let (id, owner) = key.rsplit_once('/')?;
        let member = match (id, id.strip_prefix(USER), id.strip_prefix(GROUP)) {
            (ANYONE, _, _) => Member::Anyone,
            (_, Some(user), _) if !user.is_empty() => Member::User(user.into()),
            (_, _, Some(group)) if !group.is_empty() => Member::Group(group.into()),
            _ => return None,
        };
        (!owner.is_empty()).then(|| Share {
            owner: owner.into(),
            member,
        })
    }

    fn loss(&self) -> Loss {
        Loss::directory(format_args!(
            "{}: shares IMAP folders with {}; {NOT_MIGRATED}",
            self.owner, self.member
        ))
    }
}

pub(crate) struct Sharing<'a> {
    host: &'a HostAccess,
    cancel: &'a Cancel,
}

impl<'a> Sharing<'a> {
    pub(crate) fn losses(
        host: Option<&'a HostAccess>,
        cancel: &'a Cancel,
        losses: &mut Vec<Loss>,
    ) -> Result<(), ConnectError> {
        let listed = match host {
            Some(host) => Sharing { host, cancel }.listed(losses),
            None => Err(Stop::Unlisted(NO_HOST.into())),
        };
        match listed {
            Ok(()) => Ok(()),
            Err(Stop::Unlisted(reason)) => {
                losses.push(Loss::directory(format_args!(
                    "IMAP folder sharing (Dovecot ACLs) is not migrated and the shares could not be listed ({reason}); share them again on the target"
                )));
                Ok(())
            }
            Err(Stop::Cancelled(error)) => Err(error),
        }
    }

    fn listed(&self, losses: &mut Vec<Loss>) -> Result<(), Stop> {
        if self.setting(ACL_PLUGIN)?.is_empty() {
            let driver = self.setting(ACL_DRIVER)?;
            return match driver.is_empty() {
                true => Ok(()),
                false => Err(Stop::Unlisted(format!(
                    "Dovecot 2.4 keeps the shares of acl_driver {driver:?} in acl_sharing_map, which is not read"
                ))),
            };
        }
        let dict = self.setting(SHARED_DICT)?;
        let path = dict_path(&dict)?;
        let data = match self
            .host
            .run(&HostCommand::ReadFile(Path::new(path)), self.cancel)
        {
            Ok(data) => data,
            Err(error @ HostError::Cancelled { .. }) => {
                return Err(Stop::Cancelled(error.into()));
            }
            Err(error) => {
                return match error.absence() {
                    Some(Absence::Missing) => Ok(()),
                    Some(Absence::Unreadable) => {
                        Err(Stop::Unlisted(format!("{path} could not be read")))
                    }
                    None => Err(Stop::Unlisted(error.to_string())),
                };
            }
        };
        let listing = Listing::parse(&data);
        losses.extend(listing.shares.iter().map(Share::loss));
        if listing.unreadable > 0 {
            losses.push(Loss::directory(format_args!(
                "{} of the Dovecot share dictionary {path} could not be read; {NOT_MIGRATED}",
                Counted::new(listing.unreadable, "entry", "entries")
            )));
        }
        Ok(())
    }

    fn setting(&self, name: &str) -> Result<String, Stop> {
        match self
            .host
            .run(&HostCommand::Doveconf(&[VALUE_ONLY, name]), self.cancel)
        {
            Ok(output) => match str::from_utf8(&output) {
                Ok(value) => Ok(value.trim().to_owned()),
                Err(_) => Err(Stop::Unlisted(format!(
                    "doveconf printed a {name} that is not UTF-8"
                ))),
            },
            Err(error @ HostError::Cancelled { .. }) => Err(Stop::Cancelled(error.into())),
            Err(error) => Err(Stop::Unlisted(error.to_string())),
        }
    }
}

fn dict_path(dict: &str) -> Result<&str, Stop> {
    if dict.is_empty() {
        return Err(Stop::Unlisted(format!("{SHARED_DICT} is not set")));
    }
    let Some(file) = dict.strip_prefix(FILE_DICT) else {
        return Err(Stop::Unlisted(format!(
            "{SHARED_DICT} {dict:?} is not a file: dictionary"
        )));
    };
    let path = file.split_once(':').map_or(file, |(path, _)| path);
    match path.starts_with('/') && !path.contains(VARIABLE) {
        true => Ok(path),
        false => Err(Stop::Unlisted(format!(
            "{SHARED_DICT} {dict:?} is not one fixed absolute path"
        ))),
    }
}

fn unescape(key: &[u8]) -> Option<Cow<'_, str>> {
    if !key.contains(&ESCAPE) {
        return str::from_utf8(key).ok().map(Cow::Borrowed);
    }
    let mut out = Vec::with_capacity(key.len());
    let mut bytes = key.iter();
    while let Some(&byte) = bytes.next() {
        if byte != ESCAPE {
            out.push(byte);
            continue;
        }
        out.push(match bytes.next()? {
            b'0' => 0,
            b'1' => ESCAPE,
            b't' => b'\t',
            b'r' => b'\r',
            b'n' => b'\n',
            &other => other,
        });
    }
    String::from_utf8(out).ok().map(Cow::Owned)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dovecot/acl/tests.rs"]
mod tests;
