/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::iter;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use memchr::memchr_iter;
use serde::{Deserialize, Serialize};
use url::Url;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_stalwart::provision::desired::DomainName;

pub(crate) mod acl;
pub(crate) mod inventory;
pub mod opendkim;
pub mod passwd;
pub mod postfix;

pub use opendkim::OpendkimError;
pub use passwd::PasswdError;
pub use postfix::PostfixError;

use crate::csv::AccountRow;
use crate::error::ConnectError;
use crate::host::HostAccess;
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Credential, Cx, DkimKey, Inventory, Loss,
    Method, Pacing, Principal, RawHash, Reason, Settings, SettingsCarrier, Surfaces,
};
use crate::plan::{
    Cleartext, HostAccessPlan, MasterUser, PlanSecrets, PlanValueError, SecretSlot, TlsTrust,
    optional_domain, resolve,
};
use inventory::{Directory, Forward, Keys};
use opendkim::{KeyEntry, KeySource, KeyTable};
use passwd::{BareNames, SourceHost, User};
use postfix::Postfix;

pub const MASTER_USER_SETTINGS_2_3: &str = "\
auth_master_user_separator = *
passdb {
  driver = passwd-file
  master = yes
  args = /etc/dovecot/master-users
  result_success = continue
}
";

pub const MASTER_USER_SETTINGS_2_4: &str = "\
auth_master_user_separator = *
passdb master-users {
  driver = passwd-file
  passwd_file_path = /etc/dovecot/master-users
  master = yes
  result_success = continue
}
";

pub const MASTER_ACL_SETTINGS_2_3: &str = "\
plugin {
  acl_user = %u
}
";

pub const MASTER_ACL_SETTINGS_2_4: &str = "\
acl_user = %{user}
";

pub const PASSWD_FILE: &str = "/etc/dovecot/users";
pub const POSTFIX_DIR: &str = "/etc/postfix";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub imap: Url,
    pub sieve: Option<Url>,
    pub master: Option<MasterUser>,
    pub host: Option<HostAccessPlan>,
    #[serde(default)]
    pub userdb: Userdb,
    #[serde(default = "default_postfix", with = "postfix_dir")]
    pub postfix: Option<PathBuf>,
    pub opendkim: Option<PathBuf>,
    #[serde(default, with = "optional_domain")]
    pub default_domain: Option<DomainName>,
    #[serde(default)]
    pub cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Userdb {
    pub driver: UserdbDriver,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "&'static str")]
pub enum UserdbDriver {
    PasswdFile,
    Csv,
}

impl Default for Userdb {
    fn default() -> Userdb {
        Userdb {
            driver: UserdbDriver::PasswdFile,
            path: PathBuf::from(PASSWD_FILE),
        }
    }
}

impl UserdbDriver {
    pub const fn name(self) -> &'static str {
        match self {
            UserdbDriver::PasswdFile => "passwd-file",
            UserdbDriver::Csv => "csv",
        }
    }
}

impl From<UserdbDriver> for &'static str {
    fn from(driver: UserdbDriver) -> &'static str {
        driver.name()
    }
}

impl TryFrom<String> for UserdbDriver {
    type Error = PlanValueError;

    fn try_from(name: String) -> Result<UserdbDriver, PlanValueError> {
        name.parse()
    }
}

impl FromStr for UserdbDriver {
    type Err = PlanValueError;

    fn from_str(name: &str) -> Result<UserdbDriver, PlanValueError> {
        hashify::fnc_map!(name.as_bytes(),
            "passwd-file" => Ok(UserdbDriver::PasswdFile),
            "csv" => Ok(UserdbDriver::Csv),
            _ => Err(PlanValueError::UserdbDriver(name.into()))
        )
    }
}

impl fmt::Display for UserdbDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

fn default_postfix() -> Option<PathBuf> {
    Some(PathBuf::from(POSTFIX_DIR))
}

mod postfix_dir {
    use std::path::PathBuf;

    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Off(bool),
        Dir(PathBuf),
    }

    pub fn serialize<S: Serializer>(
        dir: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match dir {
            Some(path) => path.serialize(serializer),
            None => serializer.serialize_bool(false),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::Dir(path) => Ok(Some(path)),
            Value::Off(false) => Ok(None),
            Value::Off(true) => Err(D::Error::custom(
                "postfix: expected the Postfix configuration directory, or false when the host runs no Postfix",
            )),
        }
    }
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        self.master
            .iter()
            .map(|master| (SecretSlot::MasterPassword, &master.password))
            .collect()
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.imap)
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        self.host.as_ref()
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        if self.userdb.driver == UserdbDriver::Csv {
            resolve(project_root, &mut self.userdb.path);
        }
        if let Some(master) = &mut self.master {
            master.resolve_paths(project_root);
        }
        if let Some(host) = &mut self.host {
            host.resolve_paths(project_root);
        }
    }

    fn passwd_users(
        &self,
        postfix: Option<&Postfix>,
        host: &HostAccess,
        cx: &Cx<'_>,
        remote: &mut Vec<Loss>,
    ) -> Result<Vec<User>, ConnectError> {
        let path = &self.userdb.path;
        if path.to_string_lossy().contains(VARIABLE) {
            return Err(ConnectError::UserdbVariables { path: path.clone() });
        }
        let bare = BareNames {
            mailboxes: postfix.map_or(&[], |postfix| &postfix.mailboxes),
            default_domain: self.default_domain.as_ref(),
            fallback_domain: postfix.and_then(|postfix| postfix.fallback_domain.as_ref()),
        };
        let mut users =
            User::parse_all(&host.read_file(path, cx.cancel)?, &bare).map_err(|error| {
                ConnectError::Passwd {
                    path: path.clone(),
                    error,
                }
            })?;
        let source = SourceHost::of(&self.imap);
        users.retain(|user| match user.remote_loss(&source, path) {
            Some(loss) => {
                remote.push(loss);
                false
            }
            None => true,
        });
        Ok(users)
    }
}

enum Users {
    Csv(Vec<AccountRow>),
    PasswdFile(Vec<User>),
    NeedsHost,
}

pub struct Source {
    plan: Plan,
    users: Users,
    keys: Option<KeyTable>,
    directory: Directory,
}

const VARIABLE: char = '%';
const NO_HOST_KEYS: &str = "no host access is configured, so the KeyTable cannot be read";
const HOST_KEYS_FIX: &str = "configure host access to carry the keys";

impl Source {
    pub fn from_plan(plan: &Plan, cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let postfix = cx
            .host
            .filter(|_| plan.userdb.driver == UserdbDriver::PasswdFile)
            .zip(plan.postfix.as_deref())
            .map(|(host, dir)| Postfix::read(dir, &|path| host.read_file(path, cx.cancel)))
            .transpose()?;
        let keys = cx
            .host
            .zip(plan.opendkim.as_deref())
            .map(|(host, path)| {
                KeyTable::parse(&host.read_file(path, cx.cancel)?).map_err(|error| {
                    ConnectError::Opendkim {
                        path: path.to_path_buf(),
                        error,
                    }
                })
            })
            .transpose()?;
        let mut remote = Vec::new();
        let users = match (plan.userdb.driver, cx.host) {
            (UserdbDriver::Csv, _) => Users::Csv(AccountRow::read_file(&plan.userdb.path)?),
            (UserdbDriver::PasswdFile, None) => Users::NeedsHost,
            (UserdbDriver::PasswdFile, Some(host)) => {
                Users::PasswdFile(plan.passwd_users(postfix.as_ref(), host, cx, &mut remote)?)
            }
        };
        let mut directory = match &users {
            Users::PasswdFile(users) => Directory::build(
                users,
                postfix,
                keys.as_ref()
                    .zip(plan.opendkim.as_deref())
                    .map(|(table, path)| Keys { path, table }),
            ),
            Users::Csv(_) | Users::NeedsHost => Directory::default(),
        };
        directory.inventory.losses.append(&mut remote);
        match (&keys, plan.opendkim.as_deref()) {
            (Some(table), Some(path)) => {
                Keys { path, table }.inline_losses(&mut directory.inventory.losses);
            }
            (None, Some(path)) => directory.inventory.losses.push(Loss::dkim_table(
                path,
                format_args!("{NO_HOST_KEYS}"),
                HOST_KEYS_FIX,
            )),
            (_, None) => {}
        }
        let source = Source {
            plan: plan.clone(),
            users,
            keys,
            directory,
        };
        source.mail().validate()?;
        Ok(source)
    }

    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.plan.imap,
            sieve: self.plan.sieve.as_ref(),
            master: self.plan.master.as_ref(),
            cleartext: self.plan.cleartext,
            host_connections: None,
        }
    }

    fn login<'a>(&'a self, account: &'a Principal) -> Result<(Login<'a>, &'a str), ConnectError> {
        let unknown = || ConnectError::UnknownAccount(account.address.as_str().into());
        let (password, user) = match &self.users {
            Users::Csv(rows) => {
                let row = AccountRow::find(rows, &account.address).ok_or_else(unknown)?;
                (row.password.as_ref(), row.login())
            }
            Users::PasswdFile(users) => {
                let user = User::find(users, &account.address).ok_or_else(unknown)?;
                (None, &*user.login)
            }
            Users::NeedsHost => (None, account.address.as_str()),
        };
        let login = Login::choose(self.plan.master.as_ref(), password, &account.address)?;
        Ok((login, user))
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let mail = self.mail();
        let sieve = match self.plan.sieve {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NotConfigured),
        };
        let (discovery, hashes) = match self.users {
            Users::Csv(_) => (Access::Yes(Method::Csv), Access::No(Reason::NotProvided)),
            Users::PasswdFile(_) => (
                Access::Yes(Method::PasswdFile),
                Access::Yes(Method::PasswdFile),
            ),
            Users::NeedsHost => (
                Access::No(Reason::NeedsHostAccess),
                Access::No(Reason::NeedsHostAccess),
            ),
        };
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: mail.probe_imap(cx),
                settings: sieve.clone(),
                sieve,
                calendars: Access::No(Reason::NotProvided),
                contacts: Access::No(Reason::NotProvided),
                files: Access::No(Reason::NotProvided),
                hashes,
                dkim: match (&self.keys, &self.plan.opendkim) {
                    (Some(_), _) => Access::Yes(Method::OpenDkim),
                    (None, Some(_)) => Access::No(Reason::NeedsHostAccess),
                    (None, None) => Access::No(Reason::NotConfigured),
                },
                discovery,
            },
            settings_carrier: SettingsCarrier::Sieve,
            pacing: Pacing::Unlimited,
            host_connections: self.mail().host_connections,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let mut inventory = match &self.users {
            Users::Csv(rows) => Inventory {
                domains: AccountRow::domains(rows),
                principals: rows.iter().map(AccountRow::principal).collect(),
                memberships: Vec::new(),
                losses: self.directory.inventory.losses.clone(),
            },
            Users::PasswdFile(_) => self.directory.inventory.clone(),
            Users::NeedsHost => {
                return Err(ConnectError::NeedsHostAccess("the passwd-file userdb"));
            }
        };
        let Inventory {
            domains, losses, ..
        } = &mut inventory;
        for domain in domains.iter_mut() {
            domain.dkim_selectors.clear();
            let (Some(host), Some((selector, path))) = (cx.host, self.signing_file(&domain.name))
            else {
                continue;
            };
            match host.read_key(path, cx.cancel)? {
                Ok(pem) => match opendkim::private_key(&pem) {
                    Ok(_) => domain.dkim_selectors.push(selector.into()),
                    Err(error) => {
                        losses.push(Loss::dkim_unusable(&domain.name, selector, path, &error))
                    }
                },
                Err(absence) => {
                    losses.push(Loss::dkim_absent(&domain.name, selector, path, absence))
                }
            }
        }
        acl::Sharing::losses(cx.host, cx.cancel, losses)?;
        Ok(inventory)
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let (login, user) = self.login(account)?;
        Ok(AccountAccess {
            imports: self.mail().imports(login, user, cx)?,
            losses: Vec::new(),
        })
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let (login, user) = self.login(account)?;
        self.mail().check(login, user, cx)
    }

    pub fn credential(
        &self,
        account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<Credential, ConnectError> {
        let Users::PasswdFile(users) = &self.users else {
            return Ok(Credential::None);
        };
        let user = User::find(users, &account.address)
            .ok_or_else(|| ConnectError::UnknownAccount(account.address.as_str().into()))?;
        Ok(match &user.hash {
            Some(hash) => Credential::Hash(RawHash::new(hash.expose())),
            None => Credential::None,
        })
    }

    pub fn settings(&self, account: &Principal, _cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        Ok(Settings {
            rows: None,
            losses: Forward::of(&self.directory.forwards, &account.address)
                .iter()
                .map(Forward::loss)
                .collect(),
        })
    }

    pub fn dkim(&self, domain: &DomainName, cx: &Cx<'_>) -> Result<Option<DkimKey>, ConnectError> {
        let (Some(host), Some((selector, path))) = (cx.host, self.signing_file(domain)) else {
            return Ok(None);
        };
        let data = match host.read_key(path, cx.cancel)? {
            Ok(data) => data,
            Err(absence) => {
                absence.warn_dkim(cx.logger, domain, path);
                return Ok(None);
            }
        };
        let (algorithm, private_key) =
            opendkim::private_key(&data).map_err(|error| ConnectError::Opendkim {
                path: path.to_path_buf(),
                error,
            })?;
        Ok(Some(DkimKey {
            selector: selector.into(),
            algorithm,
            private_key,
        }))
    }

    fn signing_file(&self, domain: &DomainName) -> Option<(&str, &Path)> {
        match self.keys.as_ref()?.signing(domain)? {
            KeyEntry {
                key: KeySource::File(path),
                selector,
                ..
            } => Some((selector, path)),
            KeyEntry {
                key: KeySource::Inline,
                ..
            } => None,
        }
    }
}

pub(crate) fn lines(data: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    let mut start = 0;
    memchr_iter(b'\n', data)
        .chain(iter::once(data.len()))
        .filter_map(move |end| {
            let line = data.get(start..end);
            start = end + 1;
            line
        })
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .zip(1..)
        .map(|(line, number)| (number, line))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dovecot/tests.rs"]
mod tests;
