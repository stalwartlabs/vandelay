/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::str;

use vandelay_engine::logging::Counted;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_stalwart::provision::desired::EmailAddress;
use zeroize::Zeroizing;

use crate::error::ConnectError;
use crate::host::{HostAccess, HostCommand, HostError};
use crate::model::{Access, Loss, LossKind, Method, Reason};

pub(crate) const DEFAULT_MAILDIR: &str = "/srv/vmail/%d/%n/Maildir";
pub(crate) const RADICALE_CONFIG: &str = "/etc/radicale/config";
pub(crate) const DEFAULT_COLLECTIONS: &str = "/srv/radicale/collections";
const DEFAULT_HOME: &str = "/srv/vmail/%d/%n";
const MAIL_LOCATION: &[&str] = &["-h", "mail_location"];
const MAILDIR_SCHEME: &str = "maildir:";
const COLLECTION_ROOT: &str = "collection-root";
const STORAGE: &str = "[storage]";
const FILESYSTEM_FOLDER: &str = "filesystem_folder";
const HOST_ROOT: &str = "/";
const ADDRESS_SIGN: char = '@';
const HIDDEN: char = '.';
const NOT_FOUND_TEXT: &str = "No such file or directory";
const SHARED_LOSS: &str = "shared calendars are not migrated and nothing was read from them, so set them up again on the target";

pub(crate) struct HostFiles {
    maildir: Box<str>,
    radicale: Radicale,
}

enum Radicale {
    Absent,
    Unreadable(Box<str>),
    Listed { root: Box<str>, entries: Vec<Entry> },
}

struct Entry {
    key: Box<str>,
    name: Box<str>,
    holder: Holder,
}

enum Holder {
    Mailbox,
    Shared { collections: Option<usize> },
}

enum Probe {
    Found(Zeroizing<Vec<u8>>),
    Missing,
    Unknown,
}

pub(crate) enum Located {
    Local(PathBuf),
    NeedsLocalHost,
    Unreadable(Box<str>),
}

impl HostFiles {
    pub(crate) fn read(host: &HostAccess, cancel: &Cancel) -> Result<HostFiles, ConnectError> {
        Ok(HostFiles {
            maildir: Self::maildir_template(host, cancel)?,
            radicale: Self::radicale(host, cancel)?,
        })
    }

    fn maildir_template(host: &HostAccess, cancel: &Cancel) -> Result<Box<str>, ConnectError> {
        if !matches!(host, HostAccess::Local { root } if root == Path::new(HOST_ROOT)) {
            return Ok(DEFAULT_MAILDIR.into());
        }
        Ok(
            match Self::run(host, &HostCommand::Doveconf(MAIL_LOCATION), cancel)? {
                Probe::Found(output) => str::from_utf8(&output)
                    .ok()
                    .and_then(|text| mail_location(text.trim()))
                    .map_or_else(|| DEFAULT_MAILDIR.into(), String::into_boxed_str),
                Probe::Missing | Probe::Unknown => DEFAULT_MAILDIR.into(),
            },
        )
    }

    fn radicale(host: &HostAccess, cancel: &Cancel) -> Result<Radicale, ConnectError> {
        let read_config = HostCommand::ReadFile(Path::new(RADICALE_CONFIG));
        let config = Self::run(host, &read_config, cancel)?;
        let configured = match &config {
            Probe::Found(bytes) => str::from_utf8(bytes).ok().and_then(filesystem_folder),
            Probe::Missing | Probe::Unknown => None,
        };
        let folder = configured.unwrap_or(DEFAULT_COLLECTIONS);
        let root = format!("{}/{COLLECTION_ROOT}", folder.trim_end_matches('/'));
        let listing = Self::run(host, &HostCommand::ListDir(Path::new(&root)), cancel)?;
        Ok(match (config, listing) {
            (_, Probe::Found(listing)) => Radicale::Listed {
                entries: Self::entries(host, &root, &listing, cancel)?,
                root: root.into_boxed_str(),
            },
            (Probe::Missing, Probe::Missing) => Radicale::Absent,
            (Probe::Unknown, _) => Radicale::Unreadable(RADICALE_CONFIG.into()),
            (Probe::Found(_) | Probe::Missing, _) => Radicale::Unreadable(root.into_boxed_str()),
        })
    }

    fn entries(
        host: &HostAccess,
        root: &str,
        listing: &[u8],
        cancel: &Cancel,
    ) -> Result<Vec<Entry>, ConnectError> {
        let mut entries = Vec::new();
        for name in listed_names(listing) {
            let holder = if name.contains(ADDRESS_SIGN) {
                Holder::Mailbox
            } else {
                let dir = format!("{root}/{name}");
                let collections =
                    match Self::run(host, &HostCommand::ListDir(Path::new(&dir)), cancel)? {
                        Probe::Found(listing) => Some(listed_names(&listing).count()),
                        Probe::Missing | Probe::Unknown => None,
                    };
                Holder::Shared { collections }
            };
            entries.push(Entry {
                key: name.to_ascii_lowercase().into_boxed_str(),
                name: name.into(),
                holder,
            });
        }
        entries.sort_unstable_by(|a, b| a.key.cmp(&b.key).then_with(|| a.name.cmp(&b.name)));
        Ok(entries)
    }

    fn run(
        host: &HostAccess,
        command: &HostCommand<'_>,
        cancel: &Cancel,
    ) -> Result<Probe, ConnectError> {
        match host.run(command, cancel) {
            Ok(output) => Ok(Probe::Found(Zeroizing::new(output))),
            Err(error @ HostError::Cancelled { .. }) => Err(error.into()),
            Err(HostError::Read { error, .. }) if error.kind() == io::ErrorKind::NotFound => {
                Ok(Probe::Missing)
            }
            Err(HostError::Failed { stderr, .. }) if stderr.contains(NOT_FOUND_TEXT) => {
                Ok(Probe::Missing)
            }
            Err(_) => Ok(Probe::Unknown),
        }
    }

    pub(crate) fn dav(&self, host: Option<&HostAccess>) -> Access {
        match (&self.radicale, host) {
            (Radicale::Absent, _) => Access::No(Reason::NotProvided),
            (Radicale::Unreadable(path), _) => {
                Access::failed(format_args!("{path} could not be read"))
            }
            (Radicale::Listed { .. }, Some(HostAccess::Local { .. })) => {
                Access::Yes(Method::HostFiles)
            }
            (Radicale::Listed { .. }, _) => Access::No(Reason::NeedsHostAccess),
        }
    }

    pub(crate) fn remote_collections(&self, host: Option<&HostAccess>) -> Option<&str> {
        match (&self.radicale, host) {
            (_, Some(HostAccess::Local { .. })) => None,
            (Radicale::Listed { root, entries }, _)
                if entries
                    .iter()
                    .any(|entry| matches!(entry.holder, Holder::Mailbox)) =>
            {
                Some(root)
            }
            _ => None,
        }
    }

    pub(crate) fn maildir(
        &self,
        host: Option<&HostAccess>,
        address: &EmailAddress,
        cancel: &Cancel,
    ) -> Result<Located, ConnectError> {
        match expand(&self.maildir, address) {
            Some(path) => Self::local(host, path, cancel),
            None => Ok(Located::Unreadable(self.maildir.clone())),
        }
    }

    pub(crate) fn collections(
        &self,
        host: Option<&HostAccess>,
        address: &EmailAddress,
        cancel: &Cancel,
    ) -> Result<Option<Located>, ConnectError> {
        match &self.radicale {
            Radicale::Absent => Ok(None),
            Radicale::Unreadable(path) => Ok(Some(Located::Unreadable(path.clone()))),
            Radicale::Listed { root, entries } => {
                let key = address.as_str().to_ascii_lowercase();
                let index = entries.partition_point(|entry| *entry.key < *key);
                match entries.get(index) {
                    Some(entry)
                        if *entry.key == *key && matches!(entry.holder, Holder::Mailbox) =>
                    {
                        Self::local(host, format!("{root}/{}", entry.name), cancel).map(Some)
                    }
                    _ => Ok(None),
                }
            }
        }
    }

    pub(crate) fn unclaimed(
        &self,
        mailboxes: &HashSet<&str>,
        domains: &HashSet<&str>,
        losses: &mut Vec<Loss>,
    ) {
        let Radicale::Listed { root, entries } = &self.radicale else {
            return;
        };
        let mut previous: Option<&str> = None;
        for entry in entries {
            let first = previous != Some(&*entry.key);
            previous = Some(&entry.key);
            let name = &entry.name;
            let detail = match entry.holder {
                Holder::Mailbox if first && mailboxes.contains(&*entry.key) => continue,
                Holder::Shared {
                    collections: Some(count),
                } if domains.contains(&*entry.key) => format!(
                    "the Modoboa domain {name} has {} in Radicale ({root}/{name}); {SHARED_LOSS}",
                    Counted::new(count as u64, "shared calendar", "shared calendars")
                ),
                Holder::Shared { collections: None } if domains.contains(&*entry.key) => format!(
                    "the Modoboa domain {name} has shared calendars in Radicale ({root}/{name}) \
                     that could not be listed; {SHARED_LOSS}"
                ),
                Holder::Mailbox | Holder::Shared { .. } => format!(
                    "the Radicale collections {root}/{name} belong to no Modoboa mailbox, or \
                     repeat a mailbox's directory in other letter case; they are not migrated"
                ),
            };
            losses.push(Loss {
                kind: LossKind::Directory,
                detail: detail.into_boxed_str(),
            });
        }
    }

    fn local(
        host: Option<&HostAccess>,
        path: String,
        cancel: &Cancel,
    ) -> Result<Located, ConnectError> {
        let Some(host @ HostAccess::Local { root }) = host else {
            return Ok(Located::NeedsLocalHost);
        };
        match host.run(&HostCommand::Realpath(Path::new(&path)), cancel) {
            Ok(resolved) => Ok(str::from_utf8(&resolved)
                .ok()
                .map(|resolved| resolved.trim_end_matches('\n'))
                .and_then(|resolved| resolved.strip_prefix(HOST_ROOT))
                .map_or_else(
                    || Located::Unreadable(path.into_boxed_str()),
                    |relative| Located::Local(root.join(relative)),
                )),
            Err(error @ HostError::Cancelled { .. }) => Err(error.into()),
            Err(_) => Ok(Located::Unreadable(path.into_boxed_str())),
        }
    }
}

fn listed_names(listing: &[u8]) -> impl Iterator<Item = &str> {
    listing
        .split(|byte| *byte == b'\n')
        .filter_map(|name| str::from_utf8(name).ok())
        .filter(|name| !name.is_empty() && !name.starts_with(HIDDEN))
}

fn mail_location(value: &str) -> Option<String> {
    let path = value.strip_prefix(MAILDIR_SCHEME)?;
    let path = path.split_once(':').map_or(path, |(path, _)| path);
    match path.strip_prefix("~/") {
        Some(rest) => Some(format!("{DEFAULT_HOME}/{rest}")),
        None => path.starts_with('/').then(|| path.to_owned()),
    }
}

fn filesystem_folder(config: &str) -> Option<&str> {
    let mut storage = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            storage = line == STORAGE;
            continue;
        }
        if !storage {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == FILESYSTEM_FOLDER
        {
            let value = value.trim();
            return value.starts_with('/').then_some(value);
        }
    }
    None
}

fn expand(template: &str, address: &EmailAddress) -> Option<String> {
    let mut out = String::with_capacity(template.len() + address.as_str().len());
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let (lower, variable) = match chars.next()? {
            'L' => (true, chars.next()?),
            variable => (false, variable),
        };
        let value = match variable {
            'd' => address.domain().as_str(),
            'n' => address.local(),
            'u' => address.as_str(),
            '%' if !lower => {
                out.push('%');
                continue;
            }
            _ => return None,
        };
        if lower {
            out.extend(value.chars().map(|c| c.to_ascii_lowercase()));
        } else {
            out.push_str(value);
        }
    }
    let plain = Path::new(&out)
        .components()
        .skip(1)
        .all(|component| matches!(component, Component::Normal(_)));
    (out.starts_with('/') && plain).then_some(out)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/modoboa/files/tests.rs"]
mod tests;
