/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use smallvec::smallvec;
use url::Url;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_stalwart::provision::desired::DomainName;
use vandelay_stalwart::wire::dkim::{DkimAlgorithm, PrivateKeyPem};
use zeroize::Zeroizing;

pub mod rspamd;
mod ucl;
pub mod volume;

pub use volume::VolumeError;

use crate::dovecot::PostfixError;
use crate::dovecot::inventory::{Directory, Forward, Keys};
use crate::dovecot::opendkim::{self, KeyEntry, KeySource, KeyTable, OpendkimError};
use crate::dovecot::passwd::{BareNames, SourceHost, User};
use crate::error::ConnectError;
use crate::host::{Absence, HostAccess, HostCommand, HostError};
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Credential, Cx, DkimKey, Inventory, Loss,
    Method, Pacing, Principal, RawHash, Reason, Settings, SettingsCarrier, Surfaces,
};
use crate::plan::{Cleartext, HostAccessPlan, MasterUser, PlanSecrets, SecretSlot, TlsTrust};
use rspamd::Resolved;
use volume::{Direction, Quotas};

const HOST_ROOT: &str = "/";
const CONFIG_VOLUME: &str = "the docker-mailserver config volume";
const STAT: &str = "stat";
const STAT_FILE_ERROR: i32 = 1;
const OUTSIDE_FIX: &str = "copy the key under opendkim/keys in the config volume and point the KeyTable at /etc/opendkim/keys";

const NO_BARE_NAMES: BareNames<'static> = BareNames {
    mailboxes: &[],
    default_domain: None,
    fallback_domain: None,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub imap: Url,
    pub sieve: Option<Url>,
    pub master: MasterUser,
    pub host: HostAccessPlan,
    pub config: PathBuf,
    #[serde(default)]
    pub cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        smallvec![(SecretSlot::MasterPassword, &self.master.password)]
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.imap)
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        Some(&self.host)
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.master.resolve_paths(project_root);
        self.host.resolve_paths(project_root);
    }
}

struct OpenDkim {
    path: PathBuf,
    table: KeyTable,
}

enum SigningKey<'s> {
    OpenDkim { selector: &'s str, path: PathBuf },
    Rspamd(&'s rspamd::Key),
}

impl SigningKey<'_> {
    fn selector(&self) -> &str {
        match self {
            SigningKey::OpenDkim { selector, .. } => selector,
            SigningKey::Rspamd(key) => &key.selector,
        }
    }

    fn path(&self) -> &Path {
        match self {
            SigningKey::OpenDkim { path, .. } => path,
            SigningKey::Rspamd(key) => &key.path,
        }
    }

    fn decode(&self, data: &[u8]) -> Result<(DkimAlgorithm, PrivateKeyPem), OpendkimError> {
        match self {
            SigningKey::OpenDkim { .. } => opendkim::private_key(data),
            SigningKey::Rspamd(_) => rspamd::private_key(data),
        }
    }

    fn parse(self, data: &[u8]) -> Result<DkimKey, ConnectError> {
        let selector = Box::from(self.selector());
        let (algorithm, private_key) = self.decode(data).map_err(|error| match self {
            SigningKey::OpenDkim { path, .. } => ConnectError::Opendkim { path, error },
            SigningKey::Rspamd(key) => ConnectError::Dms {
                path: key.path.clone(),
                error: VolumeError::Key(error),
            },
        })?;
        Ok(DkimKey {
            selector,
            algorithm,
            private_key,
        })
    }
}

pub struct Source {
    plan: Plan,
    config: PathBuf,
    users: Vec<User>,
    sieve_logins: Vec<Box<[u8]>>,
    opendkim: Option<OpenDkim>,
    rspamd: Resolved,
    directory: Directory,
}

struct Volume<'a> {
    host: &'a HostAccess,
    dir: &'a Path,
    names: Vec<u8>,
    cx: &'a Cx<'a>,
}

impl Volume<'_> {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn optional(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, ConnectError> {
        if !volume::listed(&self.names, name) {
            return Ok(None);
        }
        self.host
            .read_file(&self.path(name), self.cx.cancel)
            .map(Some)
    }

    fn trust_below(&self, path: &Path) -> Result<(), ConnectError> {
        let realpath = self
            .host
            .run(&HostCommand::Realpath(path), self.cx.cancel)?;
        ConfigRoot {
            host: self.host,
            dir: self.dir,
            cancel: self.cx.cancel,
        }
        .resolve(path, &realpath)
        .map(drop)
    }

    fn trust(&self, chain: &[&Path], files: &[&Path]) -> Result<(), ConnectError> {
        let paths: Vec<&Path> = chain.iter().chain(files).copied().collect();
        let stat = self.host.run(&HostCommand::Stat(&paths), self.cx.cancel)?;
        volume::trusted(chain, files, &stat).map_err(|(path, error)| ConnectError::Dms {
            path: path.to_path_buf(),
            error,
        })
    }

    fn losses(
        &self,
        name: &str,
        losses: &mut Vec<Loss>,
        add: impl Fn(&Path, &[u8], &mut Vec<Loss>) -> Result<(), PostfixError>,
    ) -> Result<(), ConnectError> {
        if let Some(data) = self.optional(name)? {
            add(&self.path(name), &data, losses)?;
        }
        Ok(())
    }
}

impl Source {
    pub fn from_plan(plan: &Plan, cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let host = cx
            .host
            .ok_or(ConnectError::NeedsHostAccess(CONFIG_VOLUME))?;
        if !plan.config.is_absolute() {
            return Err(ConnectError::Dms {
                path: plan.config.clone(),
                error: VolumeError::RelativeConfig,
            });
        }
        let config = volume::resolved(&host.run(&HostCommand::Realpath(&plan.config), cx.cancel)?)
            .ok_or_else(|| ConnectError::Dms {
                path: plan.config.clone(),
                error: VolumeError::Realpath,
            })?;
        let volume = Volume {
            host,
            dir: &config,
            names: host.run(&HostCommand::ListDir(&config), cx.cancel)?,
            cx,
        };
        let dms = |name: &str, error| ConnectError::Dms {
            path: volume.path(name),
            error,
        };
        if !volume::listed(&volume.names, volume::ACCOUNTS) {
            return Err(dms(volume::ACCOUNTS, VolumeError::NotFileProvisioner));
        }
        if !volume::listed(&volume.names, volume::MASTERS) {
            return Err(dms(
                volume::MASTERS,
                VolumeError::MastersMissing(plan.master.name.clone()),
            ));
        }
        let mut chain: Vec<&Path> = config.ancestors().collect();
        if matches!(host, HostAccess::Local { root } if root != Path::new(HOST_ROOT)) {
            chain.pop();
        }
        let files: Vec<PathBuf> = volume::TRUSTED
            .iter()
            .filter(|name| volume::listed(&volume.names, name))
            .map(|name| volume.path(name))
            .collect();
        let files: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        volume.trust(&chain, &files)?;
        if !volume::has_master(
            &host.read_file(&volume.path(volume::MASTERS), cx.cancel)?,
            &plan.master.name,
        ) {
            return Err(dms(
                volume::MASTERS,
                VolumeError::MasterMissing(plan.master.name.clone()),
            ));
        }
        let accounts = host.read_file(&volume.path(volume::ACCOUNTS), cx.cancel)?;
        let mut losses = Vec::new();
        let quotas = volume.optional(volume::QUOTAS)?;
        let userdb = volume::userdb(
            &accounts,
            &Quotas::parse(
                &volume.path(volume::QUOTAS),
                quotas.as_deref().map_or(&[][..], Vec::as_slice),
                &mut losses,
            ),
        )
        .map_err(|error| dms(volume::ACCOUNTS, error))?;
        let accounts_path = volume.path(volume::ACCOUNTS);
        let mut users =
            User::parse_all(&userdb, &NO_BARE_NAMES).map_err(|error| ConnectError::Passwd {
                path: accounts_path.clone(),
                error,
            })?;
        let mut sieve_logins = Vec::new();
        for name in volume.names.split(|byte| *byte == b'\n') {
            if let Some(what) = volume::unmigrated(name) {
                losses.push(Loss::directory(format_args!(
                    "{}: {what}",
                    config
                        .join(String::from_utf8_lossy(name).as_ref())
                        .display()
                )));
            } else if let Some(login) = volume::sieve_login(name) {
                sieve_logins.push(Box::from(login));
            }
        }
        sieve_logins.sort_unstable();
        let source = SourceHost::of(&plan.imap);
        users.retain(|user| match user.remote_loss(&source, &accounts_path) {
            Some(loss) => {
                losses.push(loss);
                false
            }
            None => true,
        });
        let postfix = volume::virtual_aliases(
            volume.path(volume::VIRTUAL),
            volume
                .optional(volume::VIRTUAL)?
                .as_deref()
                .map(Vec::as_slice),
            &users,
        )?;
        volume.losses(volume::REGEXP, &mut losses, |path, data, losses| {
            volume::unsupported_lines(path, data, "the regular expression alias", losses);
            Ok(())
        })?;
        volume.losses(volume::LOCAL_ALIASES, &mut losses, |path, data, losses| {
            volume::unsupported_lines(path, data, "the local alias", losses);
            Ok(())
        })?;
        volume.losses(volume::SEND_ACCESS, &mut losses, |path, data, losses| {
            volume::restrictions(path, data, Direction::Send, losses)
        })?;
        volume.losses(volume::RECEIVE_ACCESS, &mut losses, |path, data, losses| {
            volume::restrictions(path, data, Direction::Receive, losses)
        })?;
        let opendkim = Self::opendkim(&volume)?;
        let mut directory = Directory::build(
            &users,
            Some(postfix),
            opendkim.as_ref().map(|opendkim| Keys {
                path: &opendkim.path,
                table: &opendkim.table,
            }),
        );
        let rspamd = Resolved::discover(
            &volume,
            &mut directory.inventory.domains,
            opendkim.as_ref().map(|opendkim| &opendkim.table),
            &mut losses,
        )?;
        directory.inventory.losses.append(&mut losses);
        if let Some(opendkim) = &opendkim {
            let keys = Keys {
                path: &opendkim.path,
                table: &opendkim.table,
            };
            keys.inline_losses(&mut directory.inventory.losses);
            for entry in opendkim.table.signers() {
                if let KeySource::File(stored) = &entry.key
                    && volume::key_path(&config, stored).is_none()
                {
                    directory.inventory.losses.push(Loss::dkim_uncarried(
                        &entry.domain,
                        &entry.selector,
                        format_args!(
                            "{}:{}: the key is at {}, outside {}, so it is not in the config volume",
                            opendkim.path.display(),
                            entry.line,
                            stored.display(),
                            volume::CONTAINER_OPENDKIM
                        ),
                        OUTSIDE_FIX,
                    ));
                }
            }
        }
        let source = Source {
            plan: plan.clone(),
            config,
            users,
            sieve_logins,
            opendkim,
            rspamd,
            directory,
        };
        source.mail().validate()?;
        Ok(source)
    }

    fn opendkim(volume: &Volume<'_>) -> Result<Option<OpenDkim>, ConnectError> {
        if !volume::listed(&volume.names, volume::OPENDKIM) {
            return Ok(None);
        }
        let dir = volume.path(volume::OPENDKIM);
        let names = volume
            .host
            .run(&HostCommand::ListDir(&dir), volume.cx.cancel)?;
        if !volume::listed(&names, volume::KEY_TABLE) {
            return Ok(None);
        }
        let path = dir.join(volume::KEY_TABLE);
        volume.trust_below(&path)?;
        let data = volume.host.read_file(&path, volume.cx.cancel)?;
        let table = KeyTable::parse(&data).map_err(|error| ConnectError::Opendkim {
            path: path.clone(),
            error,
        })?;
        Ok(Some(OpenDkim { path, table }))
    }

    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.plan.imap,
            sieve: self.plan.sieve.as_ref(),
            master: Some(&self.plan.master),
            cleartext: self.plan.cleartext,
            host_connections: None,
        }
    }

    fn user(&self, account: &Principal) -> Result<&User, ConnectError> {
        User::find(&self.users, &account.address)
            .ok_or_else(|| ConnectError::UnknownAccount(account.address.as_str().into()))
    }

    fn login<'a>(&'a self, account: &'a Principal) -> Result<(Login<'a>, &'a User), ConnectError> {
        let user = self.user(account)?;
        let login = Login::choose(Some(&self.plan.master), None, &account.address)?;
        Ok((login, user))
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let mail = self.mail();
        let sieve = match self.plan.sieve {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NotConfigured),
        };
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: mail.probe_imap(cx),
                settings: sieve.clone(),
                sieve,
                calendars: Access::No(Reason::NotProvided),
                contacts: Access::No(Reason::NotProvided),
                files: Access::No(Reason::NotProvided),
                hashes: Access::Yes(Method::DmsConfig),
                dkim: match (&self.opendkim, self.rspamd.keys.is_empty()) {
                    (Some(_), _) => Access::Yes(Method::OpenDkim),
                    (None, false) => Access::Yes(Method::Rspamd),
                    (None, true) => Access::No(Reason::NotConfigured),
                },
                discovery: Access::Yes(Method::DmsConfig),
            },
            settings_carrier: SettingsCarrier::Sieve,
            pacing: Pacing::Unlimited,
            host_connections: mail.host_connections,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let host = cx
            .host
            .ok_or(ConnectError::NeedsHostAccess(CONFIG_VOLUME))?;
        let root = self.config_root(host, cx);
        let mut inventory = self.directory.inventory.clone();
        for domain in &mut inventory.domains {
            if domain.dkim_selectors.is_empty() {
                continue;
            }
            let Some(key) = self.signing_key(&domain.name) else {
                domain.dkim_selectors.clear();
                continue;
            };
            let loss = match root.read_key(key.path())? {
                Ok(data) => match key.decode(&data) {
                    Ok(_) => continue,
                    Err(error) => {
                        Loss::dkim_unusable(&domain.name, key.selector(), key.path(), &error)
                    }
                },
                Err(absence) => {
                    Loss::dkim_absent(&domain.name, key.selector(), key.path(), absence)
                }
            };
            domain.dkim_selectors.clear();
            inventory.losses.push(loss);
        }
        Ok(inventory)
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let (login, user) = self.login(account)?;
        if user.disabled {
            return Ok(AccountAccess::disabled(account));
        }
        Ok(AccountAccess {
            imports: self.mail().imports(login, &user.login, cx)?,
            losses: Vec::new(),
        })
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let (login, user) = self.login(account)?;
        if user.disabled {
            return login.disabled_check(account);
        }
        self.mail().check(login, &user.login, cx)
    }

    pub fn credential(
        &self,
        account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<Credential, ConnectError> {
        Ok(match &self.user(account)?.hash {
            Some(hash) => Credential::Hash(RawHash::new(hash.expose())),
            None => Credential::None,
        })
    }

    pub fn settings(&self, account: &Principal, _cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        let forwards = Forward::of(&self.directory.forwards, &account.address);
        let mut losses = Vec::with_capacity(forwards.len() + 1);
        losses.extend(forwards.iter().map(Forward::loss));
        if let Some(User { login, .. }) = User::find(&self.users, &account.address)
            && self
                .sieve_logins
                .binary_search_by(|listed| (**listed).cmp(login.as_bytes()))
                .is_ok()
        {
            losses.push(Loss::rule(format_args!(
                "{}{}: docker-mailserver installs this filter as the user's active ~/.dovecot.sieve, which vandelay does not read; it migrates only if ManageSieve lists it as a script, so check the user's filter on the target",
                self.config.join(&**login).display(),
                volume::USER_SIEVE
            )));
        }
        Ok(Settings { rows: None, losses })
    }

    pub fn dkim(&self, domain: &DomainName, cx: &Cx<'_>) -> Result<Option<DkimKey>, ConnectError> {
        let (Some(host), Some(key)) = (cx.host, self.signing_key(domain)) else {
            return Ok(None);
        };
        match self.config_root(host, cx).read_key(key.path())? {
            Ok(data) => key.parse(&data).map(Some),
            Err(absence) => {
                absence.warn_dkim(cx.logger, domain, key.path());
                Ok(None)
            }
        }
    }

    fn config_root<'a>(&'a self, host: &'a HostAccess, cx: &'a Cx<'_>) -> ConfigRoot<'a> {
        ConfigRoot {
            host,
            dir: &self.config,
            cancel: cx.cancel,
        }
    }

    fn signing_key(&self, domain: &DomainName) -> Option<SigningKey<'_>> {
        if self.rspamd.conflicts.binary_search(domain).is_ok() {
            return None;
        }
        let Some(entry) = self
            .opendkim
            .as_ref()
            .and_then(|opendkim| opendkim.table.signing(domain))
        else {
            let index = self
                .rspamd
                .keys
                .binary_search_by(|(known, _)| known.cmp(domain))
                .ok()?;
            return self
                .rspamd
                .keys
                .get(index)
                .map(|(_, key)| SigningKey::Rspamd(key));
        };
        let KeyEntry {
            key: KeySource::File(stored),
            selector,
            ..
        } = entry
        else {
            return None;
        };
        Some(SigningKey::OpenDkim {
            selector,
            path: volume::key_path(&self.config, stored)?,
        })
    }
}

struct ConfigRoot<'a> {
    host: &'a HostAccess,
    dir: &'a Path,
    cancel: &'a Cancel,
}

impl ConfigRoot<'_> {
    fn read_key(&self, path: &Path) -> Result<Result<Zeroizing<Vec<u8>>, Absence>, ConnectError> {
        let realpath = match self.host.run(&HostCommand::Realpath(path), self.cancel) {
            Ok(realpath) => realpath,
            Err(error) => return error.into_absence().map(Err),
        };
        let resolved = match self.resolve(path, &realpath) {
            Ok(resolved) => resolved,
            Err(error) => return gone(&error).map(Err).ok_or(error),
        };
        self.host.read_key(&resolved, self.cancel)
    }

    fn resolve(&self, path: &Path, realpath: &[u8]) -> Result<PathBuf, ConnectError> {
        let refused = |error| ConnectError::Dms {
            path: path.to_path_buf(),
            error,
        };
        let resolved = volume::resolved(realpath).ok_or_else(|| refused(VolumeError::Realpath))?;
        if !resolved.starts_with(self.dir) {
            return Err(refused(VolumeError::Escapes));
        }
        let paths: Vec<&Path> = resolved
            .ancestors()
            .take_while(|dir| *dir != self.dir)
            .collect();
        let stat = self.host.run(&HostCommand::Stat(&paths), self.cancel)?;
        volume::trusted(&[], &paths, &stat).map_err(|(path, error)| ConnectError::Dms {
            path: path.to_path_buf(),
            error,
        })?;
        Ok(resolved)
    }
}

fn gone(error: &ConnectError) -> Option<Absence> {
    match error {
        ConnectError::Host(HostError::Failed {
            program: STAT,
            status,
            stderr,
        }) if status.code() == Some(STAT_FILE_ERROR) => Some(Absence::of(stderr)),
        _ => None,
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dms/tests.rs"]
mod tests;
