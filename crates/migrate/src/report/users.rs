/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};

use encodify::base64::STANDARD;
use rusqlite::{Connection, Row};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Serialize, Serializer};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use vandelay_stalwart::provision::ObjectKind;

use super::{PasswordKind, malformed, password_kinds, text, time};
use crate::flow::id::named_ids;
use crate::flow::table::csv_field;
use crate::jobs::{AccountId, JobState};
use crate::plan::Plan;
use crate::project::ProjectError;
use crate::scheduler::{DESIRED_GROUPS, account_kind};
use crate::secrets::password::{TempKey, TempPasswords};

pub const USERS_COLUMNS: [&str; 10] = [
    "address",
    "display_name",
    "kind",
    "aliases",
    "groups",
    "members",
    "quota",
    "password",
    "switched_at",
    "temporary_password",
];

const NO_PASSWORD: &str = "none";
const FORMULA_LEADS: &[u8] = b"=+-@\t\r";
const ROW_BYTES: usize = 160;
const LDIF_VERSION: &str = "version: 1\n";
const ACCOUNTS: &str = "SELECT c.id, c.state, c.target_address, c.boundary_at, p.id, p.kind, \
     p.address, p.display_name, p.aliases, p.quota \
     FROM accounts c JOIN principals p ON p.id = c.principal ORDER BY c.id";
const DOMAINS: &str =
    "SELECT lower(key) FROM provisioned WHERE kind = 'domain' AND target_id IS NOT NULL";
const MEMBERS: &str = "SELECT principal, member FROM members ORDER BY principal, member";
const LDIF_HEADER: &str = "# Load into a directory whose schema defines the mailAlias attribute (see Stalwart's LDAP directory guide).\n";
const PEOPLE: &str = "ou=people";
const GROUPS: &str = "ou=groups";

named_ids! {
    UserKind {
        User => "user",
        Group => "group",
        Resource => "resource",
        List => "list",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRow {
    pub account: Option<AccountId>,
    pub address: Box<str>,
    pub display_name: Option<Box<str>>,
    pub kind: UserKind,
    pub aliases: Vec<Box<str>>,
    pub groups: Vec<Box<str>>,
    pub members: Vec<Box<str>>,
    pub quota: Option<u64>,
    pub password: Option<PasswordKind>,
    pub switched_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Users {
    pub rows: Vec<UserRow>,
}

struct Reader<'a> {
    plan: &'a Plan,
    domains: HashSet<Box<str>>,
    passwords: HashMap<Box<str>, PasswordKind>,
    rows: Vec<UserRow>,
    sources: HashMap<Box<str>, usize>,
    groups: HashMap<i64, usize>,
}

impl Users {
    pub fn read(conn: &Connection, plan: &Plan) -> Result<Users, ProjectError> {
        let tx = conn.unchecked_transaction()?;
        let mut reader = Reader {
            plan,
            domains: HashSet::new(),
            passwords: password_kinds(&tx)?,
            rows: Vec::new(),
            sources: HashMap::new(),
            groups: HashMap::new(),
        };
        if plan.provisioning.aliases {
            let mut select = tx.prepare_cached(DOMAINS)?;
            let mut rows = select.query([])?;
            while let Some(row) = rows.next()? {
                reader
                    .domains
                    .insert(row.get::<_, String>(0)?.into_boxed_str());
            }
        }
        reader.accounts(&tx)?;
        if plan.desires_groups() {
            reader.desired_groups(&tx)?;
        }
        reader.members(&tx)?;
        Ok(Users {
            rows: reader.into_rows(),
        })
    }

    pub fn temporary(&self) -> impl Iterator<Item = AccountId> + '_ {
        self.rows.iter().filter_map(UserRow::temporary_account)
    }

    pub fn write_csv(&self, passwords: Option<&TempPasswords>, out: &mut String) {
        let columns = match passwords {
            Some(_) => &USERS_COLUMNS[..],
            None => &USERS_COLUMNS[..USERS_COLUMNS.len() - 1],
        };
        for (index, column) in columns.iter().enumerate() {
            csv_field(out, index, column);
        }
        out.push('\n');
        out.reserve(self.rows.len() * ROW_BYTES);
        let mut cell = String::new();
        for row in &self.rows {
            csv_field(out, 0, &row.address);
            csv_text(
                out,
                1,
                row.display_name.as_deref().unwrap_or_default(),
                &mut cell,
            );
            csv_field(out, 2, row.kind.name());
            for (index, list) in [(3, &row.aliases), (4, &row.groups), (5, &row.members)] {
                cell.clear();
                for (n, address) in list.iter().enumerate() {
                    if n > 0 {
                        cell.push(' ');
                    }
                    cell.push_str(address);
                }
                csv_field(out, index, &cell);
            }
            cell.clear();
            if let Some(quota) = row.quota {
                let _ = write!(cell, "{quota}");
            }
            csv_field(out, 6, &cell);
            csv_field(out, 7, row.password_name());
            let switched_at = row.switched_at.and_then(|at| at.format(&Rfc3339).ok());
            csv_field(out, 8, switched_at.as_deref().unwrap_or_default());
            if let Some(passwords) = passwords {
                csv_field(
                    out,
                    9,
                    row.temporary_password(passwords).unwrap_or_default(),
                );
            }
            out.push('\n');
        }
    }

    pub fn write_json(
        &self,
        passwords: Option<&TempPasswords>,
        out: &mut Vec<u8>,
    ) -> Result<(), ProjectError> {
        out.reserve(self.rows.len() * ROW_BYTES * 2);
        serde_json::to_writer_pretty(
            out,
            &JsonRows {
                rows: &self.rows,
                passwords,
            },
        )
        .map_err(|_| malformed("users export"))
    }

    pub fn write_ldif(
        &self,
        base_dn: &str,
        passwords: Option<&TempPasswords>,
        out: &mut String,
    ) -> Vec<Box<str>> {
        let dns: HashMap<&str, &UserRow> =
            self.rows.iter().map(|row| (&*row.address, row)).collect();
        let written = self.ldif_entries();
        let mut warnings = Vec::new();
        let mut dn = String::new();
        out.reserve(self.rows.len() * ROW_BYTES * 2);
        out.push_str(LDIF_VERSION);
        out.push_str(LDIF_HEADER);
        for row in &self.rows {
            match row.kind {
                UserKind::User | UserKind::Resource => {
                    out.push('\n');
                    row.dn(base_dn, &mut dn);
                    ldif_line(out, "dn", &dn);
                    ldif_line(out, "objectClass", "top");
                    ldif_line(out, "objectClass", "inetOrgPerson");
                    ldif_line(out, "mail", &row.address);
                    for alias in &row.aliases {
                        ldif_line(out, "mailAlias", alias);
                    }
                    ldif_line(
                        out,
                        "cn",
                        row.display_name.as_deref().unwrap_or(&row.address),
                    );
                    ldif_line(
                        out,
                        "sn",
                        row.display_name.as_deref().unwrap_or_else(|| row.local()),
                    );
                    if let Some(name) = &row.display_name {
                        ldif_line(out, "description", name);
                    }
                    if let Some(password) =
                        passwords.and_then(|passwords| row.temporary_password(passwords))
                    {
                        ldif_line(out, "userPassword", password);
                    }
                }
                UserKind::Group | UserKind::List => {
                    let mut members = row
                        .members
                        .iter()
                        .filter(|member| **member != row.address && written.contains(&***member))
                        .filter_map(|member| dns.get(&**member))
                        .peekable();
                    if !written.contains(&*row.address) || members.peek().is_none() {
                        let mut warning = String::new();
                        let _ = write!(
                            warning,
                            "{} {} has no member in the export and is left out of the LDIF file",
                            row.kind.name(),
                            row.address
                        );
                        warnings.push(warning.into_boxed_str());
                        continue;
                    }
                    out.push('\n');
                    row.dn(base_dn, &mut dn);
                    ldif_line(out, "dn", &dn);
                    ldif_line(out, "objectClass", "top");
                    ldif_line(out, "objectClass", "groupOfNames");
                    ldif_line(out, "cn", row.local());
                    ldif_line(out, "mail", &row.address);
                    for alias in &row.aliases {
                        ldif_line(out, "mailAlias", alias);
                    }
                    for member in members {
                        member.dn(base_dn, &mut dn);
                        ldif_line(out, "member", &dn);
                    }
                }
            }
        }
        warnings
    }
}

impl Users {
    fn ldif_entries(&self) -> HashSet<&str> {
        let mut written: HashSet<&str> = self.rows.iter().map(|row| &*row.address).collect();
        loop {
            let before = written.len();
            for row in self
                .rows
                .iter()
                .filter(|row| matches!(row.kind, UserKind::Group | UserKind::List))
            {
                let kept = row
                    .members
                    .iter()
                    .any(|member| *member != row.address && written.contains(&**member));
                if !kept {
                    written.remove(&*row.address);
                }
            }
            if written.len() == before {
                return written;
            }
        }
    }
}

impl Reader<'_> {
    fn aliases(&self, json: &str) -> Result<Vec<Box<str>>, ProjectError> {
        if self.domains.is_empty() {
            return Ok(Vec::new());
        }
        let mut aliases: Vec<Box<str>> =
            serde_json::from_str(json).map_err(|_| malformed("principals.aliases"))?;
        aliases.retain(|alias| {
            alias.rsplit_once('@').is_some_and(|(_, domain)| {
                self.domains.contains(domain.to_ascii_lowercase().as_str())
            })
        });
        Ok(aliases)
    }

    fn quota(&self, quota: Option<i64>) -> Option<u64> {
        quota
            .filter(|_| self.plan.provisioning.quotas)
            .and_then(|quota| u64::try_from(quota).ok())
    }

    fn accounts(&mut self, conn: &Connection) -> Result<(), ProjectError> {
        let mut select = conn.prepare_cached(ACCOUNTS)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let state = JobState::parse(text(row, 1, "accounts.state")?)
                .map_err(|_| malformed("accounts.state"))?;
            if matches!(state, JobState::Discovered | JobState::Skipped { .. }) {
                continue;
            }
            let address: Box<str> = row.get::<_, String>(2)?.into_boxed_str();
            let kind = match account_kind(text(row, 5, "principals.kind")?) {
                ObjectKind::Group => UserKind::Group,
                ObjectKind::Resource => UserKind::Resource,
                _ => UserKind::User,
            };
            let at = self.rows.len();
            if kind == UserKind::Group {
                self.groups.insert(row.get(4)?, at);
            }
            self.sources.insert(
                text(row, 6, "principals.address")?
                    .to_lowercase()
                    .into_boxed_str(),
                at,
            );
            self.rows.push(UserRow {
                account: Some(AccountId::new(row.get(0)?)),
                password: self.passwords.get(address.to_lowercase().as_str()).copied(),
                address,
                display_name: display_name(row, 7)?,
                kind,
                aliases: self.aliases(text(row, 8, "principals.aliases")?)?,
                groups: Vec::new(),
                members: Vec::new(),
                quota: self.quota(row.get(9)?),
                switched_at: time(row.get(3)?, "accounts.boundary_at")?,
            });
        }
        Ok(())
    }

    fn desired_groups(&mut self, conn: &Connection) -> Result<(), ProjectError> {
        let sql = format!(
            "SELECT p.id, p.kind, p.address, p.display_name, p.aliases, p.quota \
             FROM principals p WHERE {DESIRED_GROUPS} ORDER BY p.id"
        );
        let mut select = conn.prepare_cached(&sql)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let kind = match UserKind::from_name(text(row, 1, "principals.kind")?.as_bytes()) {
                Some(UserKind::List) => UserKind::List,
                _ => UserKind::Group,
            };
            let address: Box<str> = row.get::<_, String>(2)?.into_boxed_str();
            self.groups.insert(row.get(0)?, self.rows.len());
            self.rows.push(UserRow {
                account: None,
                password: match kind {
                    UserKind::List => None,
                    _ => self.passwords.get(address.to_lowercase().as_str()).copied(),
                },
                address,
                display_name: display_name(row, 3)?,
                kind,
                aliases: self.aliases(text(row, 4, "principals.aliases")?)?,
                groups: Vec::new(),
                members: Vec::new(),
                quota: self.quota(row.get(5)?),
                switched_at: None,
            });
        }
        Ok(())
    }

    fn members(&mut self, conn: &Connection) -> Result<(), ProjectError> {
        if self.groups.is_empty() {
            return Ok(());
        }
        let mut select = conn.prepare_cached(MEMBERS)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let Some(&group) = self.groups.get(&row.get::<_, i64>(0)?) else {
                continue;
            };
            let member = text(row, 1, "members.member")?;
            let mapped = self
                .sources
                .get(member.to_lowercase().as_str())
                .and_then(|&at| self.rows.get(at))
                .map_or_else(|| Box::from(member), |row| row.address.clone());
            if let Some(row) = self.rows.get_mut(group) {
                row.members.push(mapped);
            }
        }
        Ok(())
    }

    fn into_rows(self) -> Vec<UserRow> {
        let mut rows = self.rows;
        let targets: HashMap<Box<str>, usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.kind != UserKind::List)
            .map(|(at, row)| (row.address.to_lowercase().into_boxed_str(), at))
            .collect();
        let mut memberships = Vec::new();
        for row in rows.iter().filter(|row| row.kind == UserKind::Group) {
            for member in &row.members {
                if let Some(&at) = targets.get(member.to_lowercase().as_str()) {
                    memberships.push((at, row.address.clone()));
                }
            }
        }
        for (at, group) in memberships {
            if let Some(row) = rows.get_mut(at) {
                row.groups.push(group);
            }
        }
        rows
    }
}

fn display_name(row: &Row<'_>, column: usize) -> Result<Option<Box<str>>, ProjectError> {
    Ok(row
        .get::<_, Option<String>>(column)?
        .filter(|name| !name.is_empty())
        .map(String::into_boxed_str))
}

impl UserRow {
    pub(crate) fn temporary_account(&self) -> Option<AccountId> {
        self.account
            .filter(|_| self.password == Some(PasswordKind::Temporary))
    }

    pub(crate) fn temporary_password<'a>(&self, passwords: &'a TempPasswords) -> Option<&'a str> {
        let account = self.temporary_account()?;
        passwords
            .get(TempKey::new(account).as_str())
            .map(|secret| secret.expose())
    }

    fn password_name(&self) -> &'static str {
        self.password.map_or(NO_PASSWORD, PasswordKind::name)
    }

    fn local(&self) -> &str {
        self.address
            .rsplit_once('@')
            .map_or(&*self.address, |(local, _)| local)
    }

    fn dn(&self, base_dn: &str, out: &mut String) {
        out.clear();
        out.push_str("mail=");
        escape_rdn(&self.address, out);
        out.push(',');
        out.push_str(match self.kind {
            UserKind::User | UserKind::Resource => PEOPLE,
            UserKind::Group | UserKind::List => GROUPS,
        });
        out.push(',');
        out.push_str(base_dn);
    }
}

fn escape_rdn(value: &str, out: &mut String) {
    let last = value.len().saturating_sub(1);
    for (at, ch) in value.char_indices() {
        let edge = (at == 0 && matches!(ch, ' ' | '#')) || (at == last && ch == ' ');
        if edge || matches!(ch, ',' | '+' | '"' | '\\' | '<' | '>' | ';' | '=') {
            out.push('\\');
        }
        out.push(ch);
    }
}

fn csv_text(out: &mut String, index: usize, value: &str, scratch: &mut String) {
    if value
        .as_bytes()
        .first()
        .is_some_and(|lead| FORMULA_LEADS.contains(lead))
    {
        scratch.clear();
        scratch.push('\'');
        scratch.push_str(value);
        csv_field(out, index, scratch);
    } else {
        csv_field(out, index, value);
    }
}

fn ldif_line(out: &mut String, attribute: &str, value: &str) {
    out.push_str(attribute);
    if is_safe_string(value) {
        out.push_str(": ");
        out.push_str(value);
    } else {
        out.push_str(":: ");
        STANDARD.encode_append(value, out);
    }
    out.push('\n');
}

fn is_safe_string(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((&first, _)) = bytes.split_first() else {
        return true;
    };
    !matches!(first, b' ' | b':' | b'<')
        && bytes.last() != Some(&b' ')
        && bytes
            .iter()
            .all(|&byte| matches!(byte, 0x01..=0x09 | 0x0B..=0x0C | 0x0E..=0x7F))
}

struct JsonRows<'a> {
    rows: &'a [UserRow],
    passwords: Option<&'a TempPasswords>,
}

#[derive(Serialize)]
struct JsonRow<'a> {
    address: &'a str,
    display_name: Option<&'a str>,
    kind: UserKind,
    aliases: &'a [Box<str>],
    groups: &'a [Box<str>],
    members: &'a [Box<str>],
    quota: Option<u64>,
    password: &'static str,
    #[serde(with = "time::serde::rfc3339::option")]
    switched_at: Option<OffsetDateTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temporary_password: Option<Option<&'a str>>,
}

impl Serialize for JsonRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.rows.len()))?;
        for row in self.rows {
            seq.serialize_element(&JsonRow {
                address: &row.address,
                display_name: row.display_name.as_deref(),
                kind: row.kind,
                aliases: &row.aliases,
                groups: &row.groups,
                members: &row.members,
                quota: row.quota,
                password: row.password_name(),
                switched_at: row.switched_at,
                temporary_password: self
                    .passwords
                    .map(|passwords| row.temporary_password(passwords)),
            })?;
        }
        seq.end()
    }
}
