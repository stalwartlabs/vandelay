/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ffi::OsStr;
use std::fmt;
use std::mem;
use std::path::{Path, PathBuf};
use std::slice;

use encodify::base64::STANDARD;
use encodify::pem;
use vandelay_stalwart::provision::desired::DomainName;
use vandelay_stalwart::wire::dkim::{DkimAlgorithm, PrivateKeyPem};
use zeroize::{Zeroize, Zeroizing};

use super::Volume;
use super::ucl::{self, Object, UclError, Value};
use super::volume::{CONTAINER_CONFIG, VolumeError, below, listed};
use crate::dovecot::lines;
use crate::dovecot::opendkim::KeyTable;
use crate::dovecot::opendkim::{self, MAX_KEY_BYTES, OpendkimError};
use crate::error::ConnectError;
use crate::host::HostCommand;
use crate::model::Domain;
use crate::model::Loss;

pub const DIR: &str = "rspamd";
pub const OVERRIDE_DIR: &str = "override.d";
pub const SIGNING_CONF: &str = "dkim_signing.conf";
pub const CUSTOM_COMMANDS: &str = "custom-commands.conf";

const MODULE: &[u8] = b"dkim_signing";
const DOMAIN_VAR: &str = "$domain";
const SELECTOR_VAR: &str = "$selector";
const DEFAULT_SELECTOR: &str = "dkim";
const NO_SELECTOR: &str = "(none)";
const MAX_LABEL: usize = 63;
const PEM_BEGIN: &[u8] = b"-----BEGIN ";
const PKCS8_LABEL: &str = "PRIVATE KEY";
const ED25519_SEED: usize = 32;
const ED25519_KEYPAIR: usize = 64;
const PKCS8_ED25519_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
const MAX_MAP_ENTRIES: usize = 100_000;
const MAX_KEY_DEPTH: usize = 8;
const KEY_DIR: &str = "dkim";
const PRIVATE: &str = ".private";
const PRIVATE_TXT: &str = ".private.txt";
const KEY_STORES: [(&str, &str); 2] = [("use_redis", "Redis"), ("use_vault", "Vault")];

const MACRO_FIX: &str = "copy the included settings into dkim_signing.conf itself";
const STORE_FIX: &str =
    "write the keys to files in the config volume and name each in a `domain` entry";
const FALLBACK_FIX: &str = "keep the key files under /tmp/docker-mailserver and name each in a `domain` entry or in a selector map there";
const CUSTOM_FIX: &str = "move the dkim_signing options from custom-commands.conf into rspamd/override.d/dkim_signing.conf";
const ENTRY_FIX: &str = "give each `domain` entry a domain name, one path and one selector";
const SELECTORS_FIX: &str = "keep one selector for it in Rspamd";
const SELECTOR_FIX: &str = "use a selector made of DNS labels (RFC 6376 3.1)";
const OUTSIDE_FIX: &str = "move the key file into the config volume";
const MAP_FIX: &str = "list it once, with a selector made of DNS labels";
const MISSING_FIX: &str = "restore the key file";
const CONFLICT_FIX: &str = "remove the key of the signer that does not sign it";
const ESLD_FIX: &str = "publish the record of the key Stalwart generates under its own name";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RspamdError {
    #[error("{0}")]
    Ucl(#[from] UclError),
    #[error("the selector map has more than {MAX_MAP_ENTRIES} entries")]
    TooManyEntries,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub selector: Box<str>,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Explicit {
    Key(Key),
    Unusable(Vec<Box<str>>),
}

#[derive(Debug, Default)]
pub struct Signing {
    enabled: bool,
    use_esld: bool,
    explicit: Vec<(DomainName, Explicit)>,
    fallback: Option<Fallback>,
    pub selector_map: Option<PathBuf>,
}

#[derive(Debug)]
struct Fallback {
    selector: Box<str>,
    template: Box<str>,
    map: Vec<(DomainName, Option<Box<str>>)>,
}

enum Refusal<'a> {
    PathMap,
    Selector(&'a str),
    DefaultPath,
    Path(&'a str),
    Map(&'a str),
}

impl fmt::Display for Refusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::PathMap => {
                f.write_str("`path_map` names the key files through a map, which is not read")
            }
            Refusal::Selector(selector) => {
                write!(f, "the default selector {selector:?} is not a DNS name")
            }
            Refusal::DefaultPath => write!(
                f,
                "no `path` is set, so Rspamd looks for keys in its own directory outside {CONTAINER_CONFIG}"
            ),
            Refusal::Path(path) => write!(f, "the key path {path:?} is outside {CONTAINER_CONFIG}"),
            Refusal::Map(map) => {
                write!(
                    f,
                    "the selector map {map:?} is not a file under {CONTAINER_CONFIG}"
                )
            }
        }
    }
}

impl Signing {
    pub fn parse(
        conf_path: &Path,
        conf: &[u8],
        config: &Path,
        losses: &mut Vec<Loss>,
    ) -> Result<Signing, RspamdError> {
        let top = match ucl::parse(conf) {
            Ok(top) => top,
            Err(UclError::Macro(line, name)) => {
                losses.push(Loss::dkim_table(
                    conf_path,
                    format_args!("line {line} uses the UCL macro {name}, which is not followed"),
                    MACRO_FIX,
                ));
                return Ok(Signing::default());
            }
            Err(error) => return Err(error.into()),
        };
        let text = |key| ucl::get(&top, key).and_then(Value::text);
        let flag = |key, default| text(key).map_or(default, is_true);
        let mut signing = Signing {
            enabled: flag("enabled", true),
            use_esld: flag("use_esld", true),
            ..Signing::default()
        };
        if !signing.enabled {
            return Ok(signing);
        }
        if let Some((option, store)) = KEY_STORES.iter().find(|(option, _)| flag(option, false)) {
            losses.push(Loss::dkim_table(
                conf_path,
                format_args!("`{option} = true`: Rspamd reads its keys from {store}"),
                STORE_FIX,
            ));
            signing.enabled = false;
            return Ok(signing);
        }
        for value in ucl::all(&top, "domain") {
            let Value::Object(domains) = value else {
                continue;
            };
            for (name, entry) in domains {
                let Ok(domain) = DomainName::parse(name) else {
                    losses.push(Loss::dkim_table(
                        conf_path,
                        format_args!("the domain entry {name:?} is not a domain name"),
                        ENTRY_FIX,
                    ));
                    continue;
                };
                let explicit = Explicit::parse(conf_path, &domain, entry, config, losses);
                signing.explicit.push((domain, explicit));
            }
        }
        signing.dedup_explicit(conf_path, losses);
        if !flag("try_fallback", true) {
            return Ok(signing);
        }
        let template = text("path");
        let selector = text("selector").unwrap_or(DEFAULT_SELECTOR);
        let map = text("selector_map");
        let refused = if text("path_map").is_some() {
            Some(Refusal::PathMap)
        } else if !is_selector(selector) {
            Some(Refusal::Selector(selector))
        } else {
            match template {
                None => Some(Refusal::DefaultPath),
                Some(template) if volume_path(config, template).is_none() => {
                    Some(Refusal::Path(template))
                }
                Some(_) => map
                    .filter(|map| volume_path(config, map).is_none())
                    .map(Refusal::Map),
            }
        };
        match (refused, template) {
            (Some(refused), _) => losses.push(Loss::dkim_table(
                conf_path,
                format_args!("{refused}; a domain without a `domain` entry keeps no key"),
                FALLBACK_FIX,
            )),
            (None, Some(template)) => {
                signing.fallback = Some(Fallback {
                    selector: selector.into(),
                    template: template.into(),
                    map: Vec::new(),
                });
                signing.selector_map = map.and_then(|map| volume_path(config, map));
            }
            (None, None) => {}
        }
        Ok(signing)
    }

    pub fn read_selector_map(
        &mut self,
        map_path: &Path,
        data: &[u8],
        losses: &mut Vec<Loss>,
    ) -> Result<(), RspamdError> {
        let Some(fallback) = &mut self.fallback else {
            return Ok(());
        };
        for (_, line) in lines(data) {
            let Ok(line) = str::from_utf8(line) else {
                continue;
            };
            let line = line.split_once('#').map_or(line, |(line, _)| line).trim();
            let Some((domain, selector)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            let Ok(domain) = DomainName::parse(domain) else {
                continue;
            };
            if fallback.map.len() == MAX_MAP_ENTRIES {
                return Err(RspamdError::TooManyEntries);
            }
            let selector = selector.trim();
            let selector = if is_selector(selector) {
                Some(selector.into())
            } else {
                losses.push(Loss::dkim_uncarried(
                    &domain,
                    selector,
                    format_args!(
                        "{}: the selector map gives it a selector that is not a DNS name",
                        map_path.display()
                    ),
                    MAP_FIX,
                ));
                None
            };
            fallback.map.push((domain, selector));
        }
        fallback.map.sort_by(|(a, _), (b, _)| a.cmp(b));
        fallback.map.dedup_by(|later, first| {
            if later.0 != first.0 {
                return false;
            }
            if later.1 != first.1
                && let Some(selector) = first.1.take()
            {
                losses.push(Loss::dkim_uncarried(
                    &first.0,
                    &selector,
                    format_args!(
                        "{}: the selector map lists it more than once with different selectors",
                        map_path.display()
                    ),
                    MAP_FIX,
                ));
            }
            true
        });
        Ok(())
    }

    pub fn key(&self, domain: &DomainName, config: &Path) -> Option<Key> {
        if !self.enabled {
            return None;
        }
        if let Some(explicit) = self.explicit(domain) {
            return match explicit {
                Explicit::Key(key) => Some(key.clone()),
                Explicit::Unusable(_) => None,
            };
        }
        let fallback = self.fallback.as_ref()?;
        let selector = match fallback
            .map
            .binary_search_by(|(known, _)| known.cmp(domain))
        {
            Ok(index) => fallback.map.get(index)?.1.as_deref()?,
            Err(_) => &fallback.selector,
        };
        let path = fallback
            .template
            .replace(DOMAIN_VAR, domain.as_str())
            .replace(SELECTOR_VAR, selector);
        Some(Key {
            selector: selector.into(),
            path: volume_path(config, &path)?,
        })
    }

    pub fn is_explicit(&self, domain: &DomainName) -> bool {
        self.explicit(domain).is_some()
    }

    fn unusable_selectors(&self, domain: &DomainName) -> &[Box<str>] {
        match self.explicit(domain) {
            Some(Explicit::Unusable(selectors)) if self.enabled => selectors,
            _ => &[],
        }
    }

    fn explicit(&self, domain: &DomainName) -> Option<&Explicit> {
        let index = self
            .explicit
            .binary_search_by(|(known, _)| known.cmp(domain))
            .ok()?;
        self.explicit.get(index).map(|(_, explicit)| explicit)
    }

    fn dedup_explicit(&mut self, conf_path: &Path, losses: &mut Vec<Loss>) {
        self.explicit.sort_by(|(a, _), (b, _)| a.cmp(b));
        self.explicit.dedup_by(|later, first| {
            if later.0 != first.0 {
                return false;
            }
            if later.1 != first.1 {
                let mut selectors = match mem::replace(&mut first.1, Explicit::Unusable(Vec::new()))
                {
                    Explicit::Key(key) => {
                        losses.push(Loss::dkim_uncarried(
                            &first.0,
                            &key.selector,
                            format_args!(
                                "{}: it has more than one `domain` entry",
                                conf_path.display()
                            ),
                            ENTRY_FIX,
                        ));
                        vec![key.selector]
                    }
                    Explicit::Unusable(selectors) => selectors,
                };
                let added = match &mut later.1 {
                    Explicit::Key(key) => slice::from_mut(&mut key.selector),
                    Explicit::Unusable(selectors) => selectors.as_mut_slice(),
                };
                for selector in added {
                    if !selectors.contains(selector) {
                        selectors.push(mem::take(selector));
                    }
                }
                first.1 = Explicit::Unusable(selectors);
            }
            true
        });
    }

    fn parent_key(
        &self,
        listings: &mut Listings,
        volume: &Volume<'_>,
        name: &DomainName,
    ) -> Result<Option<(DomainName, Key)>, ConnectError> {
        let name = name.as_str();
        for (dot, _) in name.rmatch_indices('.').skip(1) {
            let Some(parent) = name.get(dot + 1..) else {
                continue;
            };
            let Ok(parent) = DomainName::parse(parent) else {
                continue;
            };
            if let Some(key) = self.key(&parent, volume.dir)
                && listings.contains(volume, &key.path)?
            {
                return Ok(Some((parent, key)));
            }
        }
        Ok(None)
    }
}

impl Explicit {
    fn parse(
        conf_path: &Path,
        domain: &DomainName,
        entry: &Value<'_>,
        config: &Path,
        losses: &mut Vec<Loss>,
    ) -> Explicit {
        let Value::Object(entry) = entry else {
            losses.push(Loss::dkim_uncarried(
                domain,
                NO_SELECTOR,
                format_args!("{}: its `domain` entry is not a block", conf_path.display()),
                ENTRY_FIX,
            ));
            return Explicit::Unusable(Vec::new());
        };
        let Some(Value::Array(items)) = ucl::get(entry, "selectors") else {
            return Explicit::from_entry(conf_path, domain, entry, config, losses);
        };
        if let [Value::Object(only)] = items.as_slice() {
            return Explicit::from_entry(conf_path, domain, only, config, losses);
        }
        let selectors: Vec<Box<str>> = items
            .iter()
            .filter_map(|item| match item {
                Value::Object(item) => ucl::get(item, "selector").and_then(Value::text),
                Value::Text(_) | Value::Array(_) => None,
            })
            .filter(|selector| is_selector(selector))
            .map(Box::from)
            .collect();
        let listed = selectors.join(", ");
        losses.push(Loss::dkim_uncarried(
            domain,
            if listed.is_empty() {
                NO_SELECTOR
            } else {
                &listed
            },
            format_args!("{}: it signs with several selectors", conf_path.display()),
            SELECTORS_FIX,
        ));
        Explicit::Unusable(selectors)
    }

    fn from_entry(
        conf_path: &Path,
        domain: &DomainName,
        entry: &Object<'_>,
        config: &Path,
        losses: &mut Vec<Loss>,
    ) -> Explicit {
        let text = |key| ucl::get(entry, key).and_then(Value::text);
        let (Some(path), Some(selector)) = (text("path"), text("selector")) else {
            losses.push(Loss::dkim_uncarried(
                domain,
                text("selector").unwrap_or(NO_SELECTOR),
                format_args!(
                    "{}: its entry has no key path or no selector",
                    conf_path.display()
                ),
                ENTRY_FIX,
            ));
            return Explicit::Unusable(Vec::new());
        };
        if !is_selector(selector) {
            losses.push(Loss::dkim_uncarried(
                domain,
                selector,
                format_args!("{}: the selector is not a DNS name", conf_path.display()),
                SELECTOR_FIX,
            ));
            return Explicit::Unusable(Vec::new());
        }
        match volume_path(config, path) {
            Some(path) => Explicit::Key(Key {
                selector: selector.into(),
                path,
            }),
            None => {
                losses.push(Loss::dkim_uncarried(
                    domain,
                    selector,
                    format_args!(
                        "{}: the key {path:?} is outside {CONTAINER_CONFIG}, so it is not in the config volume",
                        conf_path.display()
                    ),
                    OUTSIDE_FIX,
                ));
                Explicit::Unusable(vec![selector.into()])
            }
        }
    }
}

fn is_true(value: &str) -> bool {
    !hashify::set_ignore_case!(value.as_bytes(), "false", "no", "off")
}

pub fn is_selector(selector: &str) -> bool {
    !selector.is_empty()
        && selector.split('.').all(|label| {
            let bytes = label.as_bytes();
            matches!(
                (bytes.first(), bytes.last()),
                (Some(first), Some(last)) if first.is_ascii_alphanumeric() && last.is_ascii_alphanumeric()
            ) && bytes.len() <= MAX_LABEL
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        })
}

fn changes_module(data: &[u8]) -> Option<u64> {
    lines(data)
        .find(|(_, line)| {
            let line = line.trim_ascii();
            !line.starts_with(b"#")
                && line
                    .split(u8::is_ascii_whitespace)
                    .any(|word| word == MODULE)
        })
        .map(|(number, _)| number)
}

#[derive(Debug, Default)]
pub struct Resolved {
    pub keys: Vec<(DomainName, Key)>,
    pub conflicts: Vec<DomainName>,
}

#[derive(Default)]
struct Listings(Vec<(PathBuf, Vec<Box<[u8]>>)>);

impl Listings {
    fn contains(&mut self, volume: &Volume<'_>, path: &Path) -> Result<bool, ConnectError> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(OsStr::to_str))
        else {
            return Ok(false);
        };
        if parent == volume.dir {
            return Ok(listed(&volume.names, name));
        }
        Ok(self.listing(volume, parent)?.is_some_and(|names| {
            names
                .binary_search_by(|known| (**known).cmp(name.as_bytes()))
                .is_ok()
        }))
    }

    fn listing(
        &mut self,
        volume: &Volume<'_>,
        dir: &Path,
    ) -> Result<Option<&[Box<[u8]>]>, ConnectError> {
        let depth = dir
            .strip_prefix(volume.dir)
            .map_or(usize::MAX, |relative| relative.components().count());
        if depth > MAX_KEY_DEPTH {
            return Ok(None);
        }
        let known = match self.0.iter().position(|(known, _)| known == dir) {
            Some(index) => index,
            None if self.contains(volume, dir)? => {
                let output = volume
                    .host
                    .run(&HostCommand::ListDir(dir), volume.cx.cancel)?;
                let mut names: Vec<Box<[u8]>> = output
                    .split(|byte| *byte == b'\n')
                    .filter(|name| !name.is_empty())
                    .map(Box::from)
                    .collect();
                names.sort_unstable();
                names.dedup();
                self.0.push((dir.to_path_buf(), names));
                self.0.len() - 1
            }
            None => return Ok(None),
        };
        Ok(self.0.get(known).map(|(_, names)| names.as_slice()))
    }
}

impl Resolved {
    pub(super) fn discover(
        volume: &Volume<'_>,
        domains: &mut [Domain],
        opendkim: Option<&KeyTable>,
        losses: &mut Vec<Loss>,
    ) -> Result<Resolved, ConnectError> {
        let mut resolved = Resolved::default();
        let dir = volume.path(DIR);
        let conf = dir.join(OVERRIDE_DIR).join(SIGNING_CONF);
        let mut listings = Listings::default();
        if !listings.contains(volume, &conf)? {
            return Ok(resolved);
        }
        let failed = |path: &Path, error: RspamdError| ConnectError::Dms {
            path: path.to_path_buf(),
            error: VolumeError::Rspamd(error),
        };
        let custom = dir.join(CUSTOM_COMMANDS);
        if listings.contains(volume, &custom)? {
            volume.trust_below(&custom)?;
            if let Some(line) = changes_module(&volume.host.read_file(&custom, volume.cx.cancel)?) {
                losses.push(Loss::dkim_table(
                    &custom,
                    format_args!(
                        "line {line} changes the dkim_signing module when the container starts, so {} is not what Rspamd runs",
                        conf.display()
                    ),
                    CUSTOM_FIX,
                ));
                return Ok(resolved);
            }
        }
        volume.trust_below(&conf)?;
        let mut signing = Signing::parse(
            &conf,
            &volume.host.read_file(&conf, volume.cx.cancel)?,
            volume.dir,
            losses,
        )
        .map_err(|error| failed(&conf, error))?;
        if let Some(map) = signing.selector_map.take()
            && listings.contains(volume, &map)?
        {
            volume.trust_below(&map)?;
            signing
                .read_selector_map(
                    &map,
                    &volume.host.read_file(&map, volume.cx.cancel)?,
                    losses,
                )
                .map_err(|error| failed(&map, error))?;
        }
        let mut used = Vec::new();
        for domain in domains {
            let own = match signing.key(&domain.name, volume.dir) {
                Some(key) if listings.contains(volume, &key.path)? => Some(key),
                Some(key) => {
                    if signing.is_explicit(&domain.name) {
                        domain.record_selectors(slice::from_ref(&key.selector));
                        losses.push(Loss::dkim_uncarried(
                            &domain.name,
                            &key.selector,
                            format_args!(
                                "{}: its key file {} does not exist",
                                conf.display(),
                                key.path.display()
                            ),
                            MISSING_FIX,
                        ));
                    }
                    None
                }
                None => {
                    domain.record_selectors(signing.unusable_selectors(&domain.name));
                    None
                }
            };
            let signed_by_opendkim =
                opendkim.is_some_and(|table| table.signing(&domain.name).is_some());
            let Some(key) = own else {
                if signing.use_esld
                    && !signed_by_opendkim
                    && let Some((parent, key)) =
                        signing.parent_key(&mut listings, volume, &domain.name)?
                {
                    losses.push(Loss::dkim_uncarried(
                        &domain.name,
                        &key.selector,
                        format_args!(
                            "{}: `use_esld` is on, so Rspamd signs its mail as {parent} with the key {}",
                            conf.display(),
                            key.path.display()
                        ),
                        ESLD_FIX,
                    ));
                    used.push(key.path);
                }
                continue;
            };
            domain.record_selectors(slice::from_ref(&key.selector));
            if signed_by_opendkim {
                losses.push(Loss::dkim_uncarried(
                    &domain.name,
                    &key.selector,
                    format_args!(
                        "{}: OpenDKIM and Rspamd both hold a key for it, and the volume does not say which one signs",
                        conf.display()
                    ),
                    CONFLICT_FIX,
                ));
                resolved.conflicts.push(domain.name.clone());
                used.push(key.path);
                continue;
            }
            resolved.keys.push((domain.name.clone(), key));
        }
        resolved.keys.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        resolved.conflicts.sort_unstable();
        let keys = dir.join(KEY_DIR);
        if let Some(names) = listings.listing(volume, &keys)? {
            let mut known: Vec<&OsStr> = resolved
                .keys
                .iter()
                .map(|(_, key)| key.path.as_path())
                .chain(used.iter().map(PathBuf::as_path))
                .filter(|path| path.parent() == Some(keys.as_path()))
                .filter_map(Path::file_name)
                .collect();
            known.sort_unstable();
            unreferenced(&keys, names, &known, losses);
        }
        Ok(resolved)
    }
}

fn unreferenced(dir: &Path, names: &[Box<[u8]>], known: &[&OsStr], losses: &mut Vec<Loss>) {
    let mut unused = String::new();
    for name in names {
        let Ok(name) = str::from_utf8(name) else {
            continue;
        };
        if !(name.ends_with(PRIVATE) || name.ends_with(PRIVATE_TXT))
            || known.binary_search(&OsStr::new(name)).is_ok()
        {
            continue;
        }
        unused.push(' ');
        unused.push_str(name);
    }
    if !unused.is_empty() {
        losses.push(Loss::directory(format_args!(
            "{}: key files no discovered domain signs with ({unused} ); not migrated",
            dir.display()
        )));
    }
}

pub fn volume_path(config: &Path, path: &str) -> Option<PathBuf> {
    below(Path::new(path), CONTAINER_CONFIG).map(|relative| config.join(relative))
}

pub fn private_key(data: &[u8]) -> Result<(DkimAlgorithm, PrivateKeyPem), OpendkimError> {
    if data.len() > MAX_KEY_BYTES {
        return Err(OpendkimError::KeyTooLarge);
    }
    let trimmed = data.trim_ascii();
    if trimmed.starts_with(PEM_BEGIN) {
        return opendkim::private_key(data);
    }
    let mut decoded = [0u8; ED25519_KEYPAIR];
    let len = STANDARD.decode_slice(trimmed, &mut decoded);
    let result = match len {
        Ok(ED25519_SEED | ED25519_KEYPAIR) => {
            let mut der = [0u8; PKCS8_ED25519_PREFIX.len() + ED25519_SEED];
            let (prefix, seed) = der.split_at_mut(PKCS8_ED25519_PREFIX.len());
            prefix.copy_from_slice(&PKCS8_ED25519_PREFIX);
            if let Some(bytes) = decoded.first_chunk::<ED25519_SEED>() {
                seed.copy_from_slice(bytes);
            }
            let mut text = Zeroizing::new(String::new());
            pem::STANDARD.encode_append(PKCS8_LABEL, der.as_slice(), &mut *text);
            der.zeroize();
            Ok((
                DkimAlgorithm::Dkim1Ed25519Sha256,
                PrivateKeyPem::from(text.trim()),
            ))
        }
        _ => Err(OpendkimError::KeyFormat),
    };
    decoded.zeroize();
    result
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dms/rspamd/tests.rs"]
mod tests;
