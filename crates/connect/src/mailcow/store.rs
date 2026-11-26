/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::OnceLock;

use memchr::memchr_iter;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use vandelay_stalwart::secret::HashScheme;
use zeroize::Zeroizing;

use super::error::MailcowError;
use crate::dovecot::opendkim;
use crate::error::ConnectError;
use crate::host::{HostAccess, HostCommand};
use crate::model::{Credential, DkimKey, RawHash};

const CONTAINER_ID_LEN: usize = 64;
const SHELL: &str = "sh";
const PASSWORD_QUERY: &str = "SELECT username, authsource, JSON_VALUE(attributes, '$.force_pw_update'), password FROM mailbox WHERE kind = ''";
const PASSWORD_SCRIPT: &str = r#"MYSQL_PWD="$MYSQL_PASSWORD" exec mariadb -u"$MYSQL_USER" -N -B -r -e "$1" -- "$MYSQL_DATABASE""#;
const DKIM_SCRIPT: &str =
    r#"REDISCLI_AUTH="$REDISPASS" exec redis-cli -e HGET DKIM_PRIV_KEYS "$1""#;
const FORCED_CHANGE: &[u8] = b"1";

#[derive(Debug, Clone, Copy)]
pub enum Service {
    Mysql,
    Redis,
}

#[derive(Debug, Default)]
pub struct Containers {
    mysql: OnceLock<Box<str>>,
    redis: OnceLock<Box<str>>,
    passwords: OnceLock<Passwords>,
}

#[derive(Debug, Default)]
pub struct Passwords(Vec<(Box<str>, Credential)>);

impl Service {
    const fn name(self) -> &'static str {
        match self {
            Service::Mysql => "mysql-mailcow",
            Service::Redis => "redis-mailcow",
        }
    }

    const fn filter(self) -> &'static str {
        match self {
            Service::Mysql => "label=com.docker.compose.service=mysql-mailcow",
            Service::Redis => "label=com.docker.compose.service=redis-mailcow",
        }
    }
}

impl Containers {
    fn id(
        &self,
        service: Service,
        host: &HostAccess,
        cancel: &Cancel,
    ) -> Result<&str, ConnectError> {
        let cell = match service {
            Service::Mysql => &self.mysql,
            Service::Redis => &self.redis,
        };
        if let Some(id) = cell.get() {
            return Ok(id);
        }
        let output = host.run(
            &HostCommand::Docker(&[
                "ps",
                "--no-trunc",
                "--filter",
                "status=running",
                "--filter",
                service.filter(),
                "--format",
                "{{.ID}}",
            ]),
            cancel,
        )?;
        let id = container_id(&output, service)?;
        Ok(cell.get_or_init(|| id.into()))
    }

    fn exec(
        &self,
        service: Service,
        script: &str,
        argument: &str,
        host: &HostAccess,
        cancel: &Cancel,
    ) -> Result<Zeroizing<Vec<u8>>, ConnectError> {
        let id = self.id(service, host, cancel)?;
        Ok(Zeroizing::new(host.run(
            &HostCommand::Docker(&["exec", id, SHELL, "-c", script, SHELL, argument]),
            cancel,
        )?))
    }

    pub fn passwords(
        &self,
        host: &HostAccess,
        cancel: &Cancel,
    ) -> Result<&Passwords, ConnectError> {
        if let Some(passwords) = self.passwords.get() {
            return Ok(passwords);
        }
        let output = self.exec(
            Service::Mysql,
            PASSWORD_SCRIPT,
            PASSWORD_QUERY,
            host,
            cancel,
        )?;
        let passwords = Passwords::parse(&output)?;
        Ok(self.passwords.get_or_init(|| passwords))
    }

    pub fn credential(
        &self,
        account: &EmailAddress,
        host: &HostAccess,
        cancel: &Cancel,
    ) -> Result<Credential, ConnectError> {
        self.passwords(host, cancel)?
            .get(account)
            .cloned()
            .ok_or_else(|| ConnectError::UnknownAccount(account.as_str().into()))
    }

    pub fn dkim(
        &self,
        domain: &DomainName,
        selector: &str,
        host: &HostAccess,
        cancel: &Cancel,
    ) -> Result<Option<DkimKey>, ConnectError> {
        match self.dkim_pem(domain, selector, host, cancel)? {
            Some(pem) => dkim_key(domain, selector, &pem).map(Some),
            None => Ok(None),
        }
    }

    pub fn dkim_pem(
        &self,
        domain: &DomainName,
        selector: &str,
        host: &HostAccess,
        cancel: &Cancel,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, ConnectError> {
        let mut field = String::with_capacity(selector.len() + 1 + domain.as_str().len());
        field.push_str(selector);
        field.push('.');
        field.push_str(domain.as_str());
        let output = self.exec(Service::Redis, DKIM_SCRIPT, &field, host, cancel)?;
        Ok((!output.iter().all(u8::is_ascii_whitespace)).then_some(output))
    }
}

impl Passwords {
    pub fn parse(output: &[u8]) -> Result<Passwords, MailcowError> {
        let mut rows = Vec::with_capacity(memchr_iter(b'\n', output).count());
        for line in output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let mut fields = line.splitn(4, |byte| *byte == b'\t');
            let (Some(username), Some(authsource), Some(forced), Some(hash)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(MailcowError::PasswordRow);
            };
            let username = str::from_utf8(username).map_err(|_| MailcowError::PasswordRow)?;
            let credential = if hash.is_empty()
                || forced == FORCED_CHANGE
                || !hashify::set!(authsource, "mailcow", "NULL", "")
            {
                Credential::None
            } else {
                Credential::Hash(RawHash::new(hash))
            };
            rows.push((username.to_ascii_lowercase().into_boxed_str(), credential));
        }
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(Passwords(rows))
    }

    pub fn get(&self, account: &EmailAddress) -> Option<&Credential> {
        let account = account
            .as_str()
            .bytes()
            .map(|byte| byte.to_ascii_lowercase());
        self.0
            .binary_search_by(|(username, _)| username.bytes().cmp(account.clone()))
            .ok()
            .and_then(|index| self.0.get(index))
            .map(|(_, credential)| credential)
    }

    pub fn scheme(&self, account: &EmailAddress) -> Option<HashScheme> {
        match self.get(account)? {
            Credential::Hash(hash) => HashScheme::of(hash.expose()),
            Credential::None => None,
        }
    }
}

pub fn dkim_key(domain: &DomainName, selector: &str, pem: &[u8]) -> Result<DkimKey, ConnectError> {
    let (algorithm, private_key) =
        opendkim::private_key(pem).map_err(|error| MailcowError::DkimKey {
            domain: domain.clone(),
            error,
        })?;
    Ok(DkimKey {
        selector: selector.into(),
        algorithm,
        private_key,
    })
}

pub fn container_id(output: &[u8], service: Service) -> Result<&str, MailcowError> {
    let mut lines = output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty());
    let id = match (lines.next(), lines.count()) {
        (Some(id), 0) => id,
        (first, rest) => {
            return Err(MailcowError::Container {
                service: service.name(),
                found: usize::from(first.is_some()) + rest,
            });
        }
    };
    if id.len() != CONTAINER_ID_LEN || !id.iter().all(u8::is_ascii_hexdigit) {
        return Err(MailcowError::ContainerId(service.name()));
    }
    str::from_utf8(id).map_err(|_| MailcowError::ContainerId(service.name()))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/mailcow/store/tests.rs"]
mod tests;
