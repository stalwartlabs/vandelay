/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use smallvec::{SmallVec, smallvec};
use url::Url;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::imap::automap::Automap;
use vandelay_engine::import::dav::LocalDavImport;
use vandelay_engine::import::imap::DeletedMessages;
use vandelay_engine::import::maildir::MaildirImport;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::rules::RawRules;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

pub mod directory;
mod files;
pub mod sql;

use crate::dovecot::inventory::{Directory, Forward};
use crate::dovecot::opendkim;
use crate::dovecot::passwd::User;
use crate::error::{ConnectError, NoMailReason};
use crate::host::{Absence, HostAccess, HostCommand};
use crate::iredmail::{Database, Engine, Sql};
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Carrier, Configured, Credential, Cx, DkimKey,
    Inventory, Loss, LossKind, Method, Pacing, Principal, PrincipalKind, RawHash, Reason, Settings,
    SettingsCarrier, SettingsRows, Surfaces,
};
use crate::plan::{Cleartext, HostAccessPlan, MasterUser, PlanSecrets, SecretSlot, TlsTrust};
use directory::{DkimFile, Tables};
use files::{HostFiles, Located};

pub const DEFAULT_DATABASE: &str = "modoboa";
const FORWARDING_NAME: &str = "Modoboa forwarding";
const REPLY_LOSS: &str = "an automatic reply set in Modoboa 2.3 or older, which keeps it outside Sieve; it is not migrated, so set it up again on the target";
const MAILDIR_REMOTE: &str = "the mailbox is disabled on the source, so master login cannot read it, and its Maildir is read only when vandelay runs on the Modoboa host (local host access); no mail was copied from it";
const DISABLED_SIEVE: &str = "the mailbox is disabled on the source, so master login cannot read its Sieve scripts; they were not copied";
const RADICALE_REMOTE: &str = "calendars and contacts are read from the Radicale files on the Modoboa host only when vandelay runs there (local host access); none were copied for this account";
const INBOX_DIR: &str = "cur";
const MAILDIR_FOLDER: char = '.';
const HOST_FIX: &str = "configure host access to carry the key";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub imap: Url,
    pub sieve: Option<Url>,
    pub master: MasterUser,
    pub host: HostAccessPlan,
    #[serde(default = "default_sql", deserialize_with = "modoboa_sql")]
    pub sql: Sql,
    #[serde(default)]
    pub cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SqlFields {
    #[serde(default = "postgres")]
    engine: Engine,
    #[serde(default = "default_database")]
    database: Database,
}

fn postgres() -> Engine {
    Engine::Postgres
}

fn default_database() -> Database {
    Database::plain(DEFAULT_DATABASE)
}

pub fn default_sql() -> Sql {
    Sql::postgres(DEFAULT_DATABASE)
}

fn modoboa_sql<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Sql, D::Error> {
    let SqlFields { engine, database } = SqlFields::deserialize(deserializer)?;
    Sql::new(engine, database).map_err(serde::de::Error::custom)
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

pub struct Source {
    plan: Plan,
    users: Vec<User>,
    send_only: Vec<EmailAddress>,
    keys: Vec<DkimFile>,
    replies: Vec<EmailAddress>,
    directory: Directory,
    files: HostFiles,
}

impl Source {
    pub fn from_plan(plan: &Plan, cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let host = cx
            .host
            .ok_or(ConnectError::NeedsHostAccess("the Modoboa database"))?;
        let (engine, database) = (plan.sql.engine(), plan.sql.database());
        let tables = Tables::read(engine, |query| {
            let command = HostCommand::Sql {
                engine: engine.host(),
                database: database.as_str(),
                query: engine.query(query),
            };
            Ok(Zeroizing::new(host.run(&command, cx.cancel)?))
        })?;
        Source::from_tables(plan, tables, HostFiles::read(host, cx.cancel)?)
    }

    fn from_tables(plan: &Plan, tables: Tables, files: HostFiles) -> Result<Source, ConnectError> {
        let Tables {
            users,
            mut names,
            masters,
            send_only,
            keys,
            replies,
            postfix,
            sizes,
        } = tables;
        if !masters
            .iter()
            .any(|email| email.eq_ignore_ascii_case(&plan.master.name))
        {
            return Err(ConnectError::ModoboaMaster(plan.master.name.clone()));
        }
        let mut directory = Directory::build(&users, Some(postfix), None);
        sizes.fill(&mut directory.inventory.principals);
        for principal in &mut directory.inventory.principals {
            if principal.kind == PrincipalKind::User
                && let Some(name) = User::position(&users, &principal.address)
                    .and_then(|index| names.get_mut(index))
                    .and_then(Option::take)
            {
                principal.display = Some(name);
            }
        }
        for domain in &mut directory.inventory.domains {
            if let Some(key) = DkimFile::find(&keys, &domain.name) {
                domain.dkim_selectors.push(key.selector.clone());
            }
        }
        let inventory = &directory.inventory;
        let mailboxes: HashSet<&str> = inventory
            .principals
            .iter()
            .filter(|principal| principal.kind == PrincipalKind::User)
            .map(|principal| principal.address.as_str())
            .collect();
        let domains: HashSet<&str> = inventory
            .domains
            .iter()
            .map(|domain| domain.name.as_str())
            .collect();
        let mut unclaimed = Vec::new();
        files.unclaimed(&mailboxes, &domains, &mut unclaimed);
        directory.inventory.losses.extend(unclaimed);
        let source = Source {
            plan: plan.clone(),
            users,
            send_only,
            keys,
            replies,
            directory,
            files,
        };
        source.mail().validate()?;
        Ok(source)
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

    fn send_only(&self, account: &Principal) -> bool {
        self.send_only.binary_search(&account.address).is_ok()
    }

    fn disabled_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccountAccess, ConnectError> {
        if !account.disabled {
            return Ok(AccountAccess::disabled(account));
        }
        let mut access = AccountAccess {
            imports: SmallVec::new(),
            losses: Vec::new(),
        };
        if self.plan.sieve.is_some() {
            access.losses.push(item_loss(DISABLED_SIEVE.into()));
        }
        match self.files.maildir(cx.host, &account.address, cx.cancel)? {
            Located::Local(maildir) => access.imports.push(Configured {
                import: MaildirImport {
                    maildir,
                    include: Vec::new(),
                    exclude: Vec::new(),
                    folder: Vec::new(),
                    automap: Automap::Enabled,
                    deleted: DeletedMessages::Skip,
                    source_change: SourceChange::Reject,
                }
                .into(),
                budgets: SmallVec::new(),
            }),
            Located::NeedsLocalHost => access.losses.push(item_loss(MAILDIR_REMOTE.into())),
            Located::Unreadable(path) => access.losses.push(item_loss(
                format!(
                    "the mailbox is disabled on the source, so master login cannot read it, \
                     and its Maildir {path} could not be read on the host; no mail was copied \
                     from it"
                )
                .into(),
            )),
        }
        Ok(access)
    }

    fn disabled_check(
        &self,
        login: &Login<'_>,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let mut check = login.disabled_check(account)?;
        let located = self.files.maildir(cx.host, &account.address, cx.cancel)?;
        if let Located::Local(maildir) = located {
            check.inbox = maildir.join(INBOX_DIR).is_dir();
            check.folders = Self::maildir_folders(&maildir).saturating_add(u32::from(check.inbox));
        }
        Ok(check)
    }

    fn maildir_folders(maildir: &Path) -> u32 {
        let folders = fs::read_dir(maildir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(MAILDIR_FOLDER))
            });
        u32::try_from(folders.count()).unwrap_or(u32::MAX)
    }

    fn collections(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
        access: &mut AccountAccess,
    ) -> Result<(), ConnectError> {
        let located = self
            .files
            .collections(cx.host, &account.address, cx.cancel)?;
        match located {
            Some(Located::Local(root)) => access.imports.push(Configured {
                import: LocalDavImport {
                    root,
                    source_change: SourceChange::Reject,
                }
                .into(),
                budgets: SmallVec::new(),
            }),
            Some(Located::NeedsLocalHost) => access.losses.push(item_loss(RADICALE_REMOTE.into())),
            Some(Located::Unreadable(path)) => access.losses.push(item_loss(
                format!(
                    "the Radicale data could not be read on the host ({path}); no calendars \
                     or contacts were copied for this account"
                )
                .into(),
            )),
            None => {}
        }
        Ok(())
    }

    fn dav_check(&self, account: &Principal, cx: &Cx<'_>) -> Result<Access, ConnectError> {
        let located = self
            .files
            .collections(cx.host, &account.address, cx.cancel)?;
        Ok(match located {
            Some(Located::Local(_)) => Access::Yes(Method::HostFiles),
            Some(Located::NeedsLocalHost) => Access::No(Reason::NeedsHostAccess),
            Some(Located::Unreadable(path)) => {
                Access::failed(format_args!("{path} could not be read"))
            }
            None => Access::No(Reason::NotProvided),
        })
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
                settings: Access::Yes(Method::ModoboaSql),
                sieve,
                calendars: self.files.dav(cx.host),
                contacts: self.files.dav(cx.host),
                files: Access::No(Reason::NotProvided),
                hashes: Access::Yes(Method::ModoboaSql),
                dkim: match self.keys.is_empty() {
                    true => Access::No(Reason::NotConfigured),
                    false => Access::Yes(Method::ModoboaSql),
                },
                discovery: Access::Yes(Method::ModoboaSql),
            },
            settings_carrier: SettingsCarrier::Mixed {
                vacation: Carrier::Sieve,
                forwarding: Carrier::Api,
            },
            pacing: Pacing::Unlimited,
            host_connections: mail.host_connections,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let mut inventory = self.directory.inventory.clone();
        for key in &self.keys {
            let loss = match cx.host {
                Some(host) => match key.read(host, cx.cancel)? {
                    Ok(pem) => match opendkim::private_key(&pem) {
                        Ok(_) => continue,
                        Err(error) => {
                            Loss::dkim_unusable(&key.domain, &key.selector, &key.path, &error)
                        }
                    },
                    Err(absence) => {
                        Loss::dkim_absent(&key.domain, &key.selector, &key.path, absence)
                    }
                },
                None => Loss::dkim_uncarried(
                    &key.domain,
                    &key.selector,
                    format_args!(
                        "no host access is configured to read {}",
                        key.path.display()
                    ),
                    HOST_FIX,
                ),
            };
            if let Ok(index) = inventory
                .domains
                .binary_search_by(|domain| domain.name.cmp(&key.domain))
                && let Some(domain) = inventory.domains.get_mut(index)
            {
                domain.dkim_selectors.clear();
            }
            inventory.losses.push(loss);
        }
        if let Some(root) = self.files.remote_collections(cx.host) {
            inventory.losses.push(Loss::directory(format_args!(
                "the calendars and contacts are Radicale files on the Modoboa host ({root}), which vandelay reads only when it runs on that host (local host access); with SSH host access none are copied, so run vandelay on the Modoboa host to copy them"
            )));
        }
        Ok(inventory)
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let (login, user) = self.login(account)?;
        let mut access = if user.disabled {
            self.disabled_access(account, cx)?
        } else if self.send_only(account) {
            AccountAccess {
                imports: self
                    .mail()
                    .sieve_import(&login, &user.login, cx)?
                    .into_iter()
                    .collect(),
                losses: Vec::new(),
            }
        } else {
            AccountAccess {
                imports: self.mail().imports(login, &user.login, cx)?,
                losses: Vec::new(),
            }
        };
        self.collections(account, cx, &mut access)?;
        Ok(access)
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let (login, user) = self.login(account)?;
        if user.disabled {
            let mut check = self.disabled_check(&login, account, cx)?;
            check.dav = self.dav_check(account, cx)?;
            return Ok(check);
        }
        if self.send_only(account) {
            return Err(ConnectError::NoMailAccess {
                address: account.address.as_str().into(),
                reason: NoMailReason::SendOnly,
            });
        }
        let mut check = self.mail().check(login, &user.login, cx)?;
        check.dav = self.dav_check(account, cx)?;
        Ok(check)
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
        let user = User::find(&self.users, &account.address).is_some();
        let mut losses = Vec::new();
        let forwarding = match forwards {
            [forward] if user => forward.rules(FORWARDING_NAME, &mut losses),
            _ => {
                losses.extend(forwards.iter().map(Forward::loss));
                Vec::new()
            }
        };
        if self.replies.binary_search(&account.address).is_ok() {
            losses.push(Loss::setting(format_args!(
                "{}: {REPLY_LOSS}",
                account.address
            )));
        }
        Ok(Settings {
            rows: user.then(|| SettingsRows {
                url: self.plan.imap.as_str().into(),
                identities: None,
                vacation: None,
                rules: Some(RawRules::Empty),
                forwarding: Some(forwarding),
                sieve: None,
            }),
            losses,
        })
    }

    pub fn dkim(&self, domain: &DomainName, cx: &Cx<'_>) -> Result<Option<DkimKey>, ConnectError> {
        let (Some(key), Some(host)) = (DkimFile::find(&self.keys, domain), cx.host) else {
            return Ok(None);
        };
        let pem = match key.read(host, cx.cancel)? {
            Ok(pem) => pem,
            Err(absence) => {
                absence.warn_dkim(cx.logger, domain, &key.path);
                return Ok(None);
            }
        };
        let (algorithm, private_key) =
            opendkim::private_key(&pem).map_err(|error| ConnectError::Opendkim {
                path: key.path.clone(),
                error,
            })?;
        Ok(Some(DkimKey {
            selector: key.selector.clone(),
            algorithm,
            private_key,
        }))
    }
}

fn item_loss(detail: Box<str>) -> Loss {
    Loss {
        kind: LossKind::Item,
        detail,
    }
}

impl DkimFile {
    fn read(
        &self,
        host: &HostAccess,
        cancel: &Cancel,
    ) -> Result<Result<Zeroizing<Vec<u8>>, Absence>, ConnectError> {
        host.read_key(&self.path, cancel)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/modoboa/tests.rs"]
mod tests;
