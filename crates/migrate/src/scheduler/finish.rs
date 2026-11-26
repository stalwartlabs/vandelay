/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use rusqlite::{Connection, Transaction, params};
use serde::Serialize;
use time::OffsetDateTime;
use vandelay_stalwart::provision::desired::DomainName;
use vandelay_stalwart::provision::{Ledger, ObjectKind};

use super::domain::account_in;
use super::provision::{holders, kind_code};
use super::store::{CLOSED_SKIPPED, OPEN_ACCOUNT, open_account, to_json};
use crate::flow::api::FinishStep;
use crate::jobs::{AccountId, JobState, StepReport};
use crate::plan::{Plan, PlanFingerprint, Scope};
use crate::project::ProjectError;
use crate::state::audit::{AuditAction, AuditEntry};
use crate::state::trash::retire_archives;

const RUNNER: &str = "runner";
const HELD_SAMPLE: usize = 5;
const KEPT_ARCHIVES_SAMPLE: usize = 5;
pub const CATCH_ALL_DOMAIN_WIDE: &str = "catch-alls are domain-wide, so an account-scope project does not set them; set them by hand or migrate the domain with a server-scope project";
pub const CATCH_ALL_UNLISTED: &str = "addresses the source serves outside its account list, such as a forward set only in the mail server's own configuration, are not counted; check the source for them before relying on a catch-all";
const CARRY_OFF: &str = "off";
const SKIPPED_CONFLICT: &str = "skipped.conflict";
const SKIPPED_EXISTING: &str = "skipped.existingAccount";
const CATCH_ALL_DOMAINS: &str = concat!(
    "SELECT d.id, d.source, d.catch_all IS NOT NULL, EXISTS (SELECT 1 FROM provisioned v \
     WHERE v.kind = ?6 AND v.key = lower(d.source) AND v.target_id IS NOT NULL), \
     count(c.id), coalesce(sum(c.state IN (?3, ?4, ?5)), 0) FROM domains d \
     LEFT JOIN accounts c ON c.state != ?1 AND c.state NOT LIKE ?2 \
     AND (lower(substr(c.target_address, instr(c.target_address, '@') + 1)) = lower(d.source) \
     OR EXISTS (SELECT 1 FROM principals p WHERE p.id = c.principal AND ",
    account_in!("d"),
    ")) GROUP BY d.id ORDER BY d.source"
);
macro_rules! addresses_in_held_domain {
    () => {
        "(SELECT p.address AS a UNION ALL SELECT value FROM json_each(p.aliases)) \
         WHERE lower(substr(a, instr(a, '@') + 1)) IN (SELECT name FROM held_domain)"
    };
}
macro_rules! other_address {
    () => {
        concat!(
            "EXISTS (SELECT 1 FROM ",
            addresses_in_held_domain!(),
            " AND lower(a) != lower(coalesce(c.target_address, p.address)))"
        )
    };
}
macro_rules! unknown_in_held_source {
    () => {
        concat!(
            "EXISTS (SELECT 1 FROM ",
            addresses_in_held_domain!(),
            " AND lower(substr(a, 1, instr(a, '@') - 1)) || '@' || (SELECT name FROM held_source) \
             NOT IN (SELECT lower(coalesce(c.target_address, p.address)) UNION ALL \
             SELECT lower(value) FROM json_each(p.aliases) \
             WHERE lower(substr(value, instr(value, '@') + 1)) = (SELECT name FROM held_source)))"
        )
    };
}
const LEFT_ON_SOURCE: &str = concat!(
    "WITH held_source (name) AS (SELECT lower(source) FROM domains WHERE id = ?1), \
     held_domain (name) AS (SELECT name FROM held_source \
     UNION ALL SELECT lower(j.value) FROM domains, json_each(domains.aliases) j WHERE domains.id = ?1) \
     SELECT p.address FROM principals p LEFT JOIN accounts c ON c.principal = p.id \
     WHERE p.seen_at = (SELECT max(seen_at) FROM principals) \
     AND (lower(substr(c.target_address, instr(c.target_address, '@') + 1)) \
     = (SELECT name FROM held_source) OR EXISTS (SELECT 1 FROM ",
    addresses_in_held_domain!(),
    ")) AND (c.id IN (SELECT value FROM json_each(?16)) OR c.state = ?3 OR (c.state LIKE ?4 AND (c.state NOT IN (?5, ?6) OR ",
    other_address!(),
    ")) OR ((c.state IN (?9, ?10, ?11) OR (?14 AND c.state != ?3 AND c.state NOT LIKE ?4)) \
     AND CASE ?8 WHEN ?12 THEN ",
    unknown_in_held_source!(),
    " WHEN ?13 THEN \
     lower(substr(p.address, instr(p.address, '@') + 1)) IN (SELECT name FROM held_domain) \
     AND lower(p.address) != lower(c.target_address) \
     AND NOT EXISTS (SELECT 1 FROM json_each(p.aliases) WHERE lower(value) = lower(p.address)) \
     ELSE ",
    other_address!(),
    " END) OR (c.id IS NULL AND NOT (p.kind IN (?2, ?7) AND (?15 OR EXISTS (SELECT 1 FROM provisioned v \
     WHERE v.kind = p.kind AND v.key = lower(p.address) AND v.target_id IS NOT NULL)) \
     AND CASE ?8 WHEN ?12 THEN NOT ",
    unknown_in_held_source!(),
    " WHEN ?13 THEN 1 ELSE 0 END OR (p.kind IN (?2, ?7) AND ((?8 != ?12 AND (?15 OR EXISTS (SELECT 1 \
     FROM provisioned v WHERE v.kind = p.kind AND v.key = lower(p.address) AND v.target_id IS NOT NULL))) \
     OR EXISTS (SELECT 1 FROM conflicts x WHERE x.kind = p.kind AND x.key = lower(p.address))) \
     AND NOT ",
    other_address!(),
    ")))) ORDER BY p.address"
);
const ANY_OPEN: &str = concat!(
    "SELECT EXISTS (SELECT 1 FROM accounts WHERE ",
    open_account!(),
    ")"
);
const COMPLETED_WITH_ARCHIVES: &str = "SELECT id FROM accounts WHERE state = ?1 \
     AND EXISTS (SELECT 1 FROM archives WHERE archives.account = accounts.id) ORDER BY id";
const SKIPPED_WITH_ARCHIVES: &str = "SELECT target_address FROM accounts WHERE state LIKE ?1 \
     AND EXISTS (SELECT 1 FROM archives WHERE archives.account = accounts.id) ORDER BY id";
const REVERT_ALLOWED_IP: &str = "UPDATE server_changes SET reverted_at = ?3 \
     WHERE kind = ?1 AND target_id = ?2 AND reverted_at IS NULL";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatchAllDomain {
    pub name: DomainName,
    pub catch_all: bool,
    pub provisioned: bool,
    pub accounts: u32,
    pub ready: u32,
    pub held: u32,
    pub held_sample: Vec<Box<str>>,
}

impl CatchAllDomain {
    pub fn wanted(&self) -> bool {
        self.catch_all && self.provisioned
    }

    pub fn source_clear(&self) -> bool {
        self.wanted() && self.held == 0
    }

    pub fn eligible(&self) -> bool {
        self.source_clear() && self.ready == self.accounts
    }

    pub fn write_held_sample(&self, text: &mut String) {
        for (index, address) in self.held_sample.iter().enumerate() {
            if index > 0 {
                text.push_str(", ");
            }
            text.push_str(address);
        }
        if self.held_sample.len() < self.held as usize {
            text.push_str(", ...");
        }
    }
}

struct Outlook {
    carries_groups: bool,
    unprovisioned_domain: String,
    provisioned_domain: String,
}

impl Outlook {
    fn holders(&self, domain: &CatchAllDomain) -> &str {
        if domain.provisioned {
            &self.provisioned_domain
        } else {
            &self.unprovisioned_domain
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasCarry {
    Off,
    On(Scope),
}

impl AliasCarry {
    pub fn of(plan: &Plan) -> AliasCarry {
        if plan.provisioning.aliases {
            AliasCarry::On(plan.scope)
        } else {
            AliasCarry::Off
        }
    }

    fn code(self) -> &'static str {
        match self {
            AliasCarry::Off => CARRY_OFF,
            AliasCarry::On(scope) => scope.as_str(),
        }
    }
}

pub fn catch_all_domains(
    conn: &Connection,
    carry: AliasCarry,
) -> Result<Vec<CatchAllDomain>, ProjectError> {
    read_domains(conn, carry, None)
}

pub fn catch_all_outlook(
    conn: &Connection,
    plan: &Plan,
    ledger: &Ledger,
) -> Result<Vec<CatchAllDomain>, ProjectError> {
    let holders = holders(conn, ledger, plan.cutover.mode)?;
    let outlook = Outlook {
        carries_groups: plan.desires_groups(),
        unprovisioned_domain: to_json(&holders.unprovisioned_domain, "accounts.id")?,
        provisioned_domain: to_json(&holders.provisioned_domain, "accounts.id")?,
    };
    read_domains(conn, AliasCarry::of(plan), Some(&outlook))
}

fn read_domains(
    conn: &Connection,
    carry: AliasCarry,
    outlook: Option<&Outlook>,
) -> Result<Vec<CatchAllDomain>, ProjectError> {
    let mut select = conn.prepare_cached(CATCH_ALL_DOMAINS)?;
    let mut rows = select.query((
        JobState::Discovered.name(),
        CLOSED_SKIPPED,
        JobState::Switched.name(),
        JobState::Verified.name(),
        JobState::Completed.name(),
        kind_code(ObjectKind::Domain),
    ))?;
    let mut domains = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        let id: i64 = row.get(0)?;
        domains.push((
            id,
            CatchAllDomain {
                name: DomainName::parse(&name).map_err(|_| ProjectError::StateMalformed {
                    what: "domains.source",
                })?,
                catch_all: row.get(2)?,
                provisioned: row.get(3)?,
                accounts: row.get(4)?,
                ready: row.get(5)?,
                held: 0,
                held_sample: Vec::new(),
            },
        ));
    }
    let mut left = conn.prepare_cached(LEFT_ON_SOURCE)?;
    for (id, domain) in &mut domains {
        let judged = match outlook {
            Some(_) => domain.catch_all,
            None => domain.wanted(),
        };
        if !judged {
            continue;
        }
        let mut rows = left.query(params![
            *id,
            kind_code(ObjectKind::Group),
            JobState::Discovered.name(),
            CLOSED_SKIPPED,
            SKIPPED_CONFLICT,
            SKIPPED_EXISTING,
            kind_code(ObjectKind::MailingList),
            carry.code(),
            JobState::Switched.name(),
            JobState::Verified.name(),
            JobState::Completed.name(),
            Scope::Server.as_str(),
            Scope::Account.as_str(),
            outlook.is_some(),
            outlook.is_some_and(|outlook| outlook.carries_groups && !domain.provisioned),
            outlook.map(|outlook| outlook.holders(domain)),
        ])?;
        while let Some(row) = rows.next()? {
            domain.held = domain.held.saturating_add(1);
            if domain.held_sample.len() < HELD_SAMPLE {
                domain
                    .held_sample
                    .push(row.get::<_, String>(0)?.into_boxed_str());
            }
        }
    }
    Ok(domains.into_iter().map(|(_, domain)| domain).collect())
}

pub fn any_account_open(tx: &Transaction<'_>) -> Result<bool, ProjectError> {
    Ok(tx
        .prepare_cached(ANY_OPEN)?
        .query_row(OPEN_ACCOUNT, |row| row.get(0))?)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RetiredArchives {
    pub retired: usize,
    pub skipped_kept: usize,
    pub skipped_sample: Vec<Box<str>>,
}

impl RetiredArchives {
    pub fn write_skipped_kept(&self, text: &mut String) {
        let accounts = if self.skipped_kept == 1 {
            "account"
        } else {
            "accounts"
        };
        let _ = write!(
            text,
            "kept the archives of {} skipped {accounts}, which may still hold copied data \
             (unskip to migrate them): ",
            self.skipped_kept
        );
        for (index, address) in self.skipped_sample.iter().enumerate() {
            if index > 0 {
                text.push_str(", ");
            }
            text.push_str(address);
        }
        if self.skipped_sample.len() < self.skipped_kept {
            text.push_str(", ...");
        }
    }
}

pub fn retire_completed_archives(
    tx: &Transaction<'_>,
    at: OffsetDateTime,
) -> Result<RetiredArchives, ProjectError> {
    let accounts = tx
        .prepare_cached(COMPLETED_WITH_ARCHIVES)?
        .query_map([JobState::Completed.name()], |row| {
            row.get(0).map(AccountId::new)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for &account in &accounts {
        retire_archives(tx, account, at)?;
    }
    let mut retired = RetiredArchives {
        retired: accounts.len(),
        ..RetiredArchives::default()
    };
    let mut select = tx.prepare_cached(SKIPPED_WITH_ARCHIVES)?;
    let mut rows = select.query([CLOSED_SKIPPED])?;
    while let Some(row) = rows.next()? {
        if retired.skipped_sample.len() < KEPT_ARCHIVES_SAMPLE {
            retired.skipped_sample.push(row.get(0)?);
        }
        retired.skipped_kept += 1;
    }
    Ok(retired)
}

pub fn revert_allowed_ips<'i>(
    tx: &Transaction<'_>,
    ids: impl IntoIterator<Item = &'i str>,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    let mut update = tx.prepare_cached(REVERT_ALLOWED_IP)?;
    for id in ids {
        update.execute((AuditAction::AllowedIp.as_str(), id, at.unix_timestamp()))?;
    }
    Ok(())
}

#[derive(Serialize)]
struct FinishAudit<'a> {
    #[serde(flatten)]
    report: &'a StepReport,
    plan: PlanFingerprint,
}

pub fn record_finish_step(
    tx: &Transaction<'_>,
    report: &StepReport,
    plan: PlanFingerprint,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    let detail = to_json(&FinishAudit { report, plan }, "audit.detail")?;
    AuditEntry {
        at,
        actor: RUNNER,
        action: AuditAction::from(report.step),
        object: report.step.name(),
        detail: Some(&detail),
    }
    .append(tx)
}

impl From<FinishStep> for AuditAction {
    fn from(step: FinishStep) -> AuditAction {
        match step {
            FinishStep::CatchAll => AuditAction::CatchAll,
            FinishStep::AllowedIp => AuditAction::AllowedIp,
            FinishStep::Archives => AuditAction::ArchiveDelete,
            FinishStep::Vault => AuditAction::SecretWipe,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/finish/tests.rs"]
mod tests;
