/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::slice;

use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use serde::Deserialize;
use time::OffsetDateTime;
use vandelay_connect::model::{Loss, LossKind};
use vandelay_stalwart::provision::apply::{Applied, ApplyReport, Change};
use vandelay_stalwart::provision::desired::{CredentialPlan, Desired, DomainName, EmailAddress};
use vandelay_stalwart::provision::plan::{Decision, Entry, Fresh, Plan as ProvisionPlan, Subject};
use vandelay_stalwart::provision::{
    AdoptReason, Conflict, ConflictReason, DropReason, Failure as ProvisionFailure, IntentFate,
    Ledger, ObjectKind, Origin, ProvisionKey, Recorded, Resolution,
};
use vandelay_stalwart::wire::JmapId;

use super::desired::{AliasDomainTarget, DOMAIN_ALIASES};
use super::inventory::{KindCode, PrincipalExtras};
use super::schedule::Schedules;
use super::store::{self, Account, Store};
use crate::jobs::{
    AccountId, CutoverMode, Failure, FailureKind, Hold, JobEvent, JobState, SwitchStep, TaskKind,
};
use crate::plan::{Plan, Scope};
use crate::project::ProjectError;
use crate::report::PasswordKind;
use crate::state::audit::{AuditAction, AuditEntry};
use crate::state::losses::{record_losses, record_project_losses};

const ORIGIN_INTENT: &str = "intent";
const ORIGIN_CREATED: &str = "created";
const ORIGIN_ADOPTED: &str = "adopted";
const RUNNER: &str = "runner";
const NO_CREDENTIAL: &str =
    "created on the target without a password: the source credential could not be carried again";
const STALE_MEMBER: &str = "target member no longer in the source group: ";
const UNRESOLVED_GROUP: &str = "membership not written: the group is no longer on the target";
const PASS_FAILED: &str = "membership not written: the member pass failed: ";
const FAILED: &str = "failed: ";
const DROPPED_ALIASES: &str = "aliases not provisioned: ";
const CLEAR_DOMAIN_ALIASES: &str = "DELETE FROM losses WHERE account = ?1 AND category = ?2 AND substr(detail, 1, length(?3)) = ?3";
const UPSERT_OWNED: &str = "INSERT INTO provisioned (kind, key, target_id, origin, at) VALUES (?1, ?2, ?3, ?4, ?5) \
     ON CONFLICT (kind, key) DO UPDATE SET target_id = excluded.target_id, \
     origin = excluded.origin, at = excluded.at";
const CLEAR_DROPPED: &str = "DELETE FROM losses WHERE account IS ?1 AND category = ?2 AND substr(detail, 1, length(?3)) = ?3 AND detail IS NOT ?3 || ?4";

macro_rules! object_kinds {
    ($($variant:ident => $code:literal,)+) => {
        pub(crate) const fn kind_code(kind: ObjectKind) -> &'static str {
            match kind {
                $(ObjectKind::$variant => $code,)+
            }
        }

        fn kind_parse(code: &[u8]) -> Option<ObjectKind> {
            hashify::map!(code, ObjectKind, $($code => ObjectKind::$variant,)+).copied()
        }
    };
}

object_kinds! {
    Domain => "domain",
    DkimSignature => "dkim",
    Group => "group",
    MailingList => "list",
    User => "user",
    Resource => "resource",
}

#[derive(Debug, Clone)]
pub struct SnapDomain {
    pub name: DomainName,
    pub aliases: Vec<DomainName>,
    pub dkim_selected: bool,
}

#[derive(Debug, Clone)]
pub struct SnapPrincipal {
    pub kind: Box<str>,
    pub address: EmailAddress,
    pub display: Option<Box<str>>,
    pub aliases: Vec<EmailAddress>,
    pub quota: Option<u64>,
    pub password_scheme: Option<Box<str>>,
    pub disabled: bool,
    pub extras: PrincipalExtras,
}

#[derive(Debug, Clone)]
pub struct SnapAccount {
    pub id: AccountId,
    pub state: JobState,
    pub target: EmailAddress,
    pub settled: bool,
    pub principal: SnapPrincipal,
    pub members: Vec<EmailAddress>,
}

#[derive(Debug, Clone)]
pub struct SnapGroup {
    pub principal: SnapPrincipal,
    pub members: Vec<EmailAddress>,
}

#[derive(Debug, Clone)]
pub struct SnapGroupRef {
    pub address: EmailAddress,
    pub members: Vec<EmailAddress>,
}

#[derive(Debug, Default)]
pub struct Snapshot {
    pub project_id: Box<str>,
    pub domains: Vec<SnapDomain>,
    pub accounts: Vec<SnapAccount>,
    pub proxied: Vec<SnapAccount>,
    pub groups: Vec<SnapGroup>,
    pub group_refs: Vec<SnapGroupRef>,
    pub lists: Vec<SnapGroup>,
    pub ledger: Ledger,
    pub kept_parents: Vec<DomainName>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProvisionTally {
    pub changed: Vec<AccountId>,
    pub failed: u32,
    pub unconfirmed: u32,
    pub conflicts: u32,
    pub drifted: u32,
    pub first_failure: Option<Box<str>>,
}

fn malformed(what: &'static str) -> ProjectError {
    ProjectError::StateMalformed { what }
}

fn address(text: &str, what: &'static str) -> Result<EmailAddress, ProjectError> {
    EmailAddress::parse(text).map_err(|_| malformed(what))
}

fn json<T: for<'de> Deserialize<'de>>(text: &str, what: &'static str) -> Result<T, ProjectError> {
    serde_json::from_str(text).map_err(|_| malformed(what))
}

impl SnapAccount {
    pub fn served(&self, ledger: &Ledger) -> bool {
        self.state
            .served(&self.principal.kind, &self.target, ledger)
    }
}

impl JobState {
    fn served(self, kind: &str, target: &EmailAddress, ledger: &Ledger) -> bool {
        match self {
            JobState::Switching {
                step: SwitchStep::CreateAccount,
            } => on_target(kind, target, ledger),
            JobState::Switching { .. }
            | JobState::Switched
            | JobState::Verified
            | JobState::Completed => true,
            _ => false,
        }
    }
}

fn on_target(kind: &str, target: &EmailAddress, ledger: &Ledger) -> bool {
    ledger
        .get(&ProvisionKey::new(account_kind(kind), target.as_str()))
        .is_some_and(|recorded| recorded.origin.target().is_some())
}

#[derive(Debug, Default)]
pub(super) struct Holders {
    pub(super) unprovisioned_domain: Vec<AccountId>,
    pub(super) provisioned_domain: Vec<AccountId>,
}

pub(super) fn holders(
    conn: &Connection,
    ledger: &Ledger,
    mode: CutoverMode,
) -> Result<Holders, ProjectError> {
    let mut select = conn.prepare_cached(SELECTED_ACCOUNTS)?;
    let mut rows = select.query((JobState::Discovered.name(), store::CLOSED_SKIPPED))?;
    let mut holders = Holders::default();
    while let Some(row) = rows.next()? {
        let id = AccountId::new(row.get(0)?);
        let state =
            JobState::parse(&row.get::<_, String>(1)?).map_err(|_| malformed("accounts.state"))?;
        let kind: String = row.get(2)?;
        let target = address(&row.get::<_, String>(3)?, "accounts.target_address")?;
        let unserved = mode == CutoverMode::Proxy && !state.served(&kind, &target, ledger);
        if unserved {
            holders.unprovisioned_domain.push(id);
        }
        if unserved || !on_target(&kind, &target, ledger) {
            holders.provisioned_domain.push(id);
        }
    }
    Ok(holders)
}

const SELECTED_ACCOUNTS: &str = "SELECT c.id, c.state, p.kind, c.target_address \
     FROM accounts c JOIN principals p ON p.id = c.principal \
     WHERE c.state != ?1 AND c.state NOT LIKE ?2";

pub(crate) const DESIRED_GROUPS: &str = "p.kind IN ('group', 'list') \
     AND p.seen_at = (SELECT max(seen_at) FROM principals) \
     AND NOT EXISTS (SELECT 1 FROM accounts c WHERE c.principal = p.id)";

impl Plan {
    pub(crate) fn desires_groups(&self) -> bool {
        self.provisioning.lists_and_groups && self.scope == Scope::Server
    }
}

const PRINCIPAL_COLUMNS: &str = "p.kind, p.address, p.display_name, p.aliases, p.quota, \
     p.password_scheme, p.extras, p.disabled";

impl SnapPrincipal {
    fn read(row: &Row<'_>, first: usize) -> Result<SnapPrincipal, ProjectError> {
        let aliases: Vec<String> = json(&row.get::<_, String>(first + 3)?, "principals.aliases")?;
        Ok(SnapPrincipal {
            kind: row.get::<_, String>(first)?.into_boxed_str(),
            address: address(&row.get::<_, String>(first + 1)?, "principals.address")?,
            display: row
                .get::<_, Option<String>>(first + 2)?
                .map(String::into_boxed_str),
            aliases: aliases
                .iter()
                .map(|alias| address(alias, "principals.aliases"))
                .collect::<Result<_, _>>()?,
            quota: row
                .get::<_, Option<i64>>(first + 4)?
                .and_then(|quota| u64::try_from(quota).ok()),
            password_scheme: row
                .get::<_, Option<String>>(first + 5)?
                .map(String::into_boxed_str),
            extras: json(&row.get::<_, String>(first + 6)?, "principals.extras")?,
            disabled: row.get(first + 7)?,
        })
    }
}

pub fn provision_snapshot(tx: &Transaction<'_>, plan: &Plan) -> Result<Snapshot, ProjectError> {
    let mut snapshot = Snapshot {
        project_id: project_id(tx)?,
        ledger: ledger(tx)?,
        ..Snapshot::default()
    };
    let mut members = members(tx)?;
    {
        let mut select = tx.prepare_cached(
            "SELECT source, aliases, json_array_length(dkim_selectors) > 0 FROM domains ORDER BY id",
        )?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let aliases: Vec<String> = json(&row.get::<_, String>(1)?, "domains.aliases")?;
            snapshot.domains.push(SnapDomain {
                name: DomainName::parse(&row.get::<_, String>(0)?)
                    .map_err(|_| malformed("domains.source"))?,
                aliases: aliases
                    .iter()
                    .map(|alias| DomainName::parse(alias).map_err(|_| malformed("domains.aliases")))
                    .collect::<Result<_, _>>()?,
                dkim_selected: row.get(2)?,
            });
        }
    }
    {
        let sql = format!(
            "SELECT c.id, c.state, c.hold, c.target_address, c.boundary_at IS NOT NULL, p.id, \
             {PRINCIPAL_COLUMNS} \
             FROM accounts c JOIN principals p ON p.id = c.principal ORDER BY c.id"
        );
        let mut select = tx.prepare_cached(&sql)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let state = JobState::parse(&row.get::<_, String>(1)?)
                .map_err(|_| malformed("accounts.state"))?;
            let hold: Hold = json(&row.get::<_, String>(2)?, "accounts.hold")?;
            let completed_proxy =
                state == JobState::Completed && plan.cutover.mode == CutoverMode::Proxy;
            if !(state.takes_part() || completed_proxy) || hold.source_gone {
                continue;
            }
            let target = address(&row.get::<_, String>(3)?, "accounts.target_address")?;
            let principal = SnapPrincipal::read(row, 6)?;
            let key = ProvisionKey::new(account_kind(&principal.kind), target.as_str());
            let settled = row.get::<_, bool>(4)?
                && snapshot
                    .ledger
                    .get(&key)
                    .is_some_and(|recorded| recorded.origin.target().is_some());
            let account = SnapAccount {
                id: AccountId::new(row.get(0)?),
                state,
                target,
                settled,
                members: members.remove(&row.get::<_, i64>(5)?).unwrap_or_default(),
                principal,
            };
            match plan.cutover.mode {
                CutoverMode::Proxy => snapshot.proxied.push(account),
                CutoverMode::Domain | CutoverMode::None => snapshot.accounts.push(account),
            }
        }
    }
    if plan.desires_groups() {
        let sql = format!(
            "SELECT p.id, {PRINCIPAL_COLUMNS} FROM principals p WHERE {DESIRED_GROUPS} ORDER BY p.id"
        );
        let mut select = tx.prepare_cached(&sql)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let principal = SnapPrincipal::read(row, 1)?;
            let group = SnapGroup {
                members: members.remove(&id).unwrap_or_default(),
                principal,
            };
            if &*group.principal.kind == KindCode::List.as_str() {
                snapshot.lists.push(group);
            } else {
                snapshot.groups.push(group);
            }
        }
    }
    Ok(snapshot)
}

pub fn account_kind(principal_kind: &str) -> ObjectKind {
    KindCode::parse(principal_kind).map_or(ObjectKind::User, KindCode::object_kind)
}

fn members(tx: &Transaction<'_>) -> Result<HashMap<i64, Vec<EmailAddress>>, ProjectError> {
    let mut members: HashMap<i64, Vec<EmailAddress>> = HashMap::new();
    let mut select = tx.prepare_cached("SELECT principal, member FROM members ORDER BY member")?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let member = address(&row.get::<_, String>(1)?, "members.member")?;
        members.entry(row.get(0)?).or_default().push(member);
    }
    Ok(members)
}

pub fn project_id(tx: &Transaction<'_>) -> Result<Box<str>, ProjectError> {
    Ok(tx
        .prepare_cached("SELECT project_id FROM meta WHERE id = 1")?
        .query_row([], |row| row.get::<_, String>(0))?
        .into_boxed_str())
}

pub fn ledger(tx: &Transaction<'_>) -> Result<Ledger, ProjectError> {
    let mut ledger = Ledger::default();
    let mut select =
        tx.prepare_cached("SELECT kind, key, target_id, origin, at FROM provisioned")?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let kind = kind_parse(row.get_ref(0)?.as_bytes().map_err(rusqlite::Error::from)?)
            .ok_or_else(|| malformed("provisioned.kind"))?;
        let key: String = row.get(1)?;
        let target: Option<String> = row.get(2)?;
        let at = store::time(row.get(4)?)?;
        let origin = match (
            row.get_ref(3)?.as_bytes().map_err(rusqlite::Error::from)?,
            target,
        ) {
            (b"intent", _) => Origin::Intent { at },
            (b"created", Some(id)) => Origin::Created(JmapId(id)),
            (b"adopted", Some(id)) => Origin::Adopted(JmapId(id)),
            _ => return Err(malformed("provisioned.origin")),
        };
        ledger.record(ProvisionKey::new(kind, key), Recorded { origin });
    }
    Ok(ledger)
}

#[derive(Debug, Clone)]
pub struct Watched {
    pub id: AccountId,
    pub target: EmailAddress,
    pub carry: bool,
}

pub fn drifted(tx: &Transaction<'_>, watched: &[Watched]) -> Result<bool, ProjectError> {
    drifted_accounts(tx, watched).map(|drifted| !drifted.is_empty())
}

fn drifted_accounts(
    tx: &Transaction<'_>,
    watched: &[Watched],
) -> Result<HashSet<AccountId>, ProjectError> {
    let mut drifted = HashSet::new();
    let mut select = tx.prepare_cached(
        "SELECT target_address, state, boundary_at IS NOT NULL FROM accounts WHERE id = ?1",
    )?;
    for account in watched {
        let row = select
            .query_row([account.id.get()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .optional()?;
        let Some((target, state, boundary)) = row else {
            drifted.insert(account.id);
            continue;
        };
        let state = JobState::parse(&state).map_err(|_| malformed("accounts.state"))?;
        if target != account.target.as_str() || !state.takes_part() || (account.carry && boundary) {
            drifted.insert(account.id);
        }
    }
    Ok(drifted)
}

pub fn record_intents(
    tx: &Transaction<'_>,
    intents: &[(ProvisionKey, OffsetDateTime)],
) -> Result<(), ProjectError> {
    let mut insert = tx.prepare_cached(
        "INSERT INTO provisioned (kind, key, origin, at) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (kind, key) DO UPDATE SET origin = excluded.origin, at = excluded.at, \
         target_id = NULL",
    )?;
    for (key, at) in intents {
        insert.execute((
            kind_code(key.kind),
            &*key.key,
            ORIGIN_INTENT,
            at.unix_timestamp(),
        ))?;
    }
    Ok(())
}

pub struct Adoption {
    pub key: ProvisionKey,
    pub id: JmapId,
    pub account: Option<AccountId>,
}

pub fn adoptions(entries: &[Entry], accounts: &[SnapAccount]) -> Vec<Adoption> {
    entries
        .iter()
        .filter_map(|entry| match &entry.decision {
            Decision::Existing {
                id,
                fresh: Fresh::Adopted(_),
                ..
            } => Some(Adoption {
                key: entry.key.clone(),
                id: id.clone(),
                account: accounts
                    .iter()
                    .find(|account| {
                        account_kind(&account.principal.kind) == entry.key.kind
                            && account.target.as_str() == &*entry.key.key
                    })
                    .map(|account| account.id),
            }),
            _ => None,
        })
        .collect()
}

pub fn record_adoptions(
    tx: &Transaction<'_>,
    adoptions: &[Adoption],
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    for adoption in adoptions {
        tx.prepare_cached(UPSERT_OWNED)?.execute((
            kind_code(adoption.key.kind),
            &*adoption.key.key,
            &adoption.id.0,
            ORIGIN_ADOPTED,
            at.unix_timestamp(),
        ))?;
        if let Some(account) = adoption.account {
            tx.prepare_cached("UPDATE accounts SET target_id = ?2 WHERE id = ?1")?
                .execute((account.get(), &adoption.id.0))?;
        }
    }
    Ok(())
}

pub fn record_account_losses(
    tx: &Transaction<'_>,
    losses: &[(AccountId, Loss)],
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    for (account, loss) in losses {
        record_losses(tx, *account, slice::from_ref(loss), at)?;
    }
    Ok(())
}

pub fn record_alias_domain_targets(
    tx: &Transaction<'_>,
    targets: &[AliasDomainTarget],
) -> Result<Vec<AccountId>, ProjectError> {
    let mut changed = Vec::with_capacity(targets.len());
    for target in targets {
        let Some(account) = Account::load(tx, target.id)? else {
            continue;
        };
        if account.state.takes_part() {
            let failure = Failure::new(
                TaskKind::Provision,
                FailureKind::Conflict,
                target.text.clone(),
                1,
            );
            Store(tx).set_failure(account.id, Some(&failure))?;
            changed.push(account.id);
        }
    }
    Ok(changed)
}

pub fn replace_domain_alias_losses(
    tx: &Transaction<'_>,
    accounts: impl Iterator<Item = AccountId>,
    losses: &[(AccountId, Loss)],
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    let mut clear = tx.prepare_cached(CLEAR_DOMAIN_ALIASES)?;
    for account in accounts {
        clear.execute((account.get(), LossKind::Setting.as_str(), DOMAIN_ALIASES))?;
    }
    record_account_losses(tx, losses, at)
}

pub fn temporary_creates(
    entries: &[Entry],
    desired: &Desired,
    snapshot: &Snapshot,
) -> Vec<AccountId> {
    let ids: HashMap<&str, AccountId> = snapshot
        .accounts
        .iter()
        .map(|account| (account.target.as_str(), account.id))
        .collect();
    entries
        .iter()
        .filter_map(|entry| match (entry.subject, &entry.decision) {
            (Subject::Account(slot), Decision::Create)
                if desired.accounts.get(slot).is_some_and(|spec| {
                    matches!(spec.credential, CredentialPlan::Temporary { .. })
                }) =>
            {
                ids.get(&*entry.key.key).copied()
            }
            _ => None,
        })
        .collect()
}

#[derive(Debug, Default)]
pub struct PlanNotes {
    pub without_credential: HashSet<ProvisionKey>,
    pub stale_memberships: Vec<(ProvisionKey, Box<str>)>,
    pub unresolved_groups: Vec<EmailAddress>,
    pub credentials: HashMap<ProvisionKey, PasswordKind>,
}

impl PlanNotes {
    pub fn of(plan: &ProvisionPlan<'_>, desired: &Desired) -> PlanNotes {
        PlanNotes {
            credentials: plan
                .entries()
                .iter()
                .filter_map(|entry| match entry.subject {
                    Subject::Account(slot) => desired
                        .accounts
                        .get(slot)
                        .map(|spec| (entry.key.clone(), PasswordKind::of(&spec.credential))),
                    _ => None,
                })
                .collect(),
            without_credential: plan.creates_without_credential().cloned().collect(),
            stale_memberships: plan
                .stale_memberships()
                .into_iter()
                .map(|stale| {
                    let member = stale.member.address.as_ref().unwrap_or(&stale.member.name);
                    (stale.group.clone(), member.clone())
                })
                .collect(),
            unresolved_groups: plan.unresolved_refs().iter().copied().cloned().collect(),
        }
    }
}

pub fn record_provisioned(
    tx: &Transaction<'_>,
    report: &ApplyReport,
    notes: &PlanNotes,
    snapshot: &Snapshot,
    watched: &[Watched],
    plan: &Plan,
    at: OffsetDateTime,
) -> Result<ProvisionTally, ProjectError> {
    let schedules = Schedules::of(&plan.cutover);
    let drifted = drifted_accounts(tx, watched)?;
    let accounts: HashMap<(ObjectKind, &str), &SnapAccount> = snapshot
        .accounts
        .iter()
        .map(|account| {
            (
                (
                    account_kind(&account.principal.kind),
                    account.target.as_str(),
                ),
                account,
            )
        })
        .collect();
    let mut tally = ProvisionTally {
        drifted: u32::try_from(drifted.len()).unwrap_or(u32::MAX),
        ..ProvisionTally::default()
    };
    let mut object = String::new();
    for (entry, applied) in report.entries.iter().zip(&report.applied) {
        let snap = accounts.get(&(entry.key.kind, &*entry.key.key)).copied();
        object.clear();
        let _ = write!(object, "{} {}", kind_code(entry.key.kind), entry.key.key);
        let credential = match entry.key.kind {
            ObjectKind::User => notes.credentials.get(&entry.key).copied(),
            ObjectKind::Group | ObjectKind::Resource => Some(
                notes
                    .credentials
                    .get(&entry.key)
                    .copied()
                    .unwrap_or(PasswordKind::Settled),
            ),
            ObjectKind::Domain | ObjectKind::DkimSignature | ObjectKind::MailingList => None,
        };
        let owner = Owner {
            account: snap.map(|snap| snap.id),
            credential,
        };
        record_entry(tx, entry, applied, owner, &object, at)?;
        let failure = entry_failure(applied);
        match &failure {
            Some((FailureKind::Conflict, _)) => tally.conflicts += 1,
            Some((kind, text)) => {
                if *kind == FailureKind::TargetUnavailable {
                    tally.unconfirmed += 1;
                } else {
                    tally.failed += 1;
                }
                audit(tx, &object, &format!("{FAILED}{text}"), at)?;
                if tally.first_failure.is_none() {
                    tally.first_failure = Some(format!("{object}: {text}").into_boxed_str());
                }
            }
            None => {}
        }
        let Some(snap) = snap else {
            continue;
        };
        if matches!(applied.resolution, Resolution::Created(_))
            && notes.without_credential.contains(&entry.key)
        {
            record_losses(
                tx,
                snap.id,
                &[Loss {
                    kind: LossKind::Setting,
                    detail: NO_CREDENTIAL.into(),
                }],
                at,
            )?;
        }
        let Some(account) = Account::load(tx, snap.id)? else {
            continue;
        };
        match failure {
            Some((kind, text)) => {
                if account.state.takes_part() {
                    let failure = Failure::new(TaskKind::Provision, kind, text.into(), 1);
                    Store(tx).set_failure(account.id, Some(&failure))?;
                    tally.changed.push(account.id);
                }
            }
            None => {
                let cleared = clear_provision_failure(tx, account.id)?;
                let moved = account.state == JobState::Selected
                    && !drifted.contains(&account.id)
                    && account
                        .transition(tx, JobEvent::Provisioned, schedules, at)?
                        .is_ok();
                if cleared || moved {
                    tally.changed.push(account.id);
                }
            }
        }
    }
    let mut detail = String::new();
    for (group, member) in &notes.stale_memberships {
        object.clear();
        let _ = write!(object, "{} {}", kind_code(group.kind), group.key);
        detail.clear();
        let _ = write!(detail, "{STALE_MEMBER}{member}");
        audit(tx, &object, &detail, at)?;
    }
    for group in &notes.unresolved_groups {
        object.clear();
        let _ = write!(object, "{} {}", kind_code(ObjectKind::Group), group);
        audit(tx, &object, UNRESOLVED_GROUP, at)?;
    }
    detail.clear();
    let _ = write!(
        detail,
        "{} objects, {} failed, {} unconfirmed, {} conflicts, {} drifted",
        report.entries.len(),
        tally.failed,
        tally.unconfirmed,
        tally.conflicts,
        tally.drifted
    );
    audit(tx, "project", &detail, at).map(|()| tally)
}

pub fn is_group_account(tx: &Transaction<'_>, account: AccountId) -> Result<bool, ProjectError> {
    let kind: Option<String> = tx
        .prepare_cached(
            "SELECT p.kind FROM accounts c JOIN principals p ON p.id = c.principal WHERE c.id = ?1",
        )?
        .query_row([account.get()], |row| row.get(0))
        .optional()?;
    Ok(kind.is_some_and(|kind| account_kind(&kind) == ObjectKind::Group))
}

pub fn record_member_pass_failure(
    tx: &Transaction<'_>,
    account: AccountId,
    error: &str,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    let Some(target) = tx
        .prepare_cached("SELECT target_address FROM accounts WHERE id = ?1")?
        .query_row([account.get()], |row| row.get::<_, String>(0))
        .optional()?
    else {
        return Ok(());
    };
    let mut object = String::with_capacity(target.len() + 8);
    let _ = write!(object, "{} {target}", kind_code(ObjectKind::Group));
    let mut detail = String::with_capacity(PASS_FAILED.len() + error.len());
    detail.push_str(PASS_FAILED);
    detail.push_str(error);
    audit(tx, &object, &detail, at)
}

fn audit(
    tx: &Transaction<'_>,
    object: &str,
    detail: &str,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    AuditEntry {
        at,
        actor: RUNNER,
        action: AuditAction::Provision,
        object,
        detail: Some(detail),
    }
    .append(tx)
}

fn clear_provision_failure(tx: &Transaction<'_>, account: AccountId) -> Result<bool, ProjectError> {
    let current: Option<String> = tx
        .prepare_cached("SELECT failure FROM accounts WHERE id = ?1")?
        .query_row([account.get()], |row| row.get(0))
        .optional()?
        .flatten();
    let Some(current) = current else {
        return Ok(false);
    };
    let failure: Failure = json(&current, "accounts.failure")?;
    if failure.during != TaskKind::Provision {
        return Ok(false);
    }
    Store(tx).set_failure(account, None)?;
    Ok(true)
}

pub(crate) fn entry_failure(applied: &Applied) -> Option<(FailureKind, String)> {
    let failure = match (&applied.resolution, &applied.change) {
        (Resolution::Conflict(conflict), _) => {
            return Some((FailureKind::Conflict, conflict_text(conflict)));
        }
        (Resolution::Failed(failure), _) | (_, Change::Failed(failure)) => failure,
        _ => return None,
    };
    Some(match failure {
        ProvisionFailure::Rejected(error) => (FailureKind::TargetRejected, error.to_string()),
        ProvisionFailure::Unconfirmed | ProvisionFailure::NotSent => (
            FailureKind::TargetUnavailable,
            "the target did not confirm the change".into(),
        ),
        ProvisionFailure::TooLarge => (
            FailureKind::TargetRejected,
            "the request exceeds the target's size limit".into(),
        ),
        ProvisionFailure::MissingDependency(key) => (
            FailureKind::MissingDependency,
            format!("{} {} is missing", kind_code(key.kind), key.key),
        ),
        ProvisionFailure::MissingSecret => (
            FailureKind::MissingSecret,
            "the temporary password is missing from the secret store".into(),
        ),
    })
}

pub(crate) fn conflict_text(conflict: &Conflict) -> String {
    match &conflict.reason {
        ConflictReason::Exists => "exists on the target".into(),
        ConflictReason::AddressTaken(address) => format!("{address} is taken on the target"),
        ConflictReason::KindMismatch => "exists on the target as another kind".into(),
        ConflictReason::IntentUnproven => {
            "exists on the target, and this project cannot prove it created it".into()
        }
        ConflictReason::OtherProject => "belongs to another vandelay project".into(),
        ConflictReason::Collides { address, with } => {
            format!(
                "{address} collides with {} {}",
                kind_code(with.kind),
                with.key
            )
        }
    }
}

const fn audit_detail(applied: &Applied) -> Option<&'static str> {
    match (&applied.resolution, &applied.change) {
        (Resolution::Created(_), _) => Some("created"),
        (
            Resolution::Adopted {
                reason: AdoptReason::InterruptedList,
                ..
            },
            _,
        ) => Some("adopted: created during an interrupted run"),
        (
            Resolution::Adopted {
                reason: AdoptReason::Operator,
                ..
            },
            _,
        ) => Some("adopted at the operator's request"),
        (
            Resolution::Adopted {
                reason: AdoptReason::Existing,
                ..
            },
            _,
        ) => Some("adopted: already on the target"),
        (Resolution::Kept { .. }, Change::Updated) => Some("updated"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
struct Owner {
    account: Option<AccountId>,
    credential: Option<PasswordKind>,
}

fn record_entry(
    tx: &Transaction<'_>,
    entry: &Entry,
    applied: &Applied,
    owner: Owner,
    object: &str,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    let Owner {
        account,
        credential,
    } = owner;
    let kind = kind_code(entry.key.kind);
    let key = &*entry.key.key;
    let owned = match &applied.resolution {
        Resolution::Created(id) => Some((ORIGIN_CREATED, id)),
        Resolution::Adopted { id, .. } => Some((ORIGIN_ADOPTED, id)),
        Resolution::Kept { .. } | Resolution::Skipped(_) => None,
        Resolution::Conflict(conflict) => {
            record_conflict(tx, kind, key, conflict, at)?;
            None
        }
        Resolution::Failed(_) => None,
    };
    if let Some((origin, id)) = owned {
        tx.prepare_cached(UPSERT_OWNED)?.execute((
            kind,
            key,
            &id.0,
            origin,
            at.unix_timestamp(),
        ))?;
        tx.prepare_cached("DELETE FROM conflicts WHERE kind = ?1 AND key = ?2")?
            .execute((kind, key))?;
    } else if applied.intent == Some(IntentFate::Clear) {
        tx.prepare_cached("DELETE FROM provisioned WHERE kind = ?1 AND key = ?2 AND origin = ?3")?
            .execute((kind, key, ORIGIN_INTENT))?;
    }
    if let (
        Some(account),
        Resolution::Created(id) | Resolution::Adopted { id, .. } | Resolution::Kept { id, .. },
    ) = (account, &applied.resolution)
    {
        tx.prepare_cached("UPDATE accounts SET target_id = ?2 WHERE id = ?1")?
            .execute((account.get(), &id.0))?;
    }
    if let Some(text) = audit_detail(applied) {
        match (credential, &applied.resolution) {
            (
                Some(credential),
                Resolution::Created(_)
                | Resolution::Adopted {
                    reason: AdoptReason::InterruptedList,
                    ..
                },
            ) => {
                let mut detail = String::with_capacity(text.len() + 24);
                detail.push_str(text);
                credential.write_audit(&mut detail);
                audit(tx, object, &detail, at)?;
            }
            _ => audit(tx, object, text, at)?,
        }
    }
    if matches!(
        entry.key.kind,
        ObjectKind::Domain | ObjectKind::DkimSignature
    ) || !matches!(
        applied.resolution,
        Resolution::Created(_) | Resolution::Adopted { .. } | Resolution::Kept { .. }
    ) {
        return Ok(());
    }
    let mut detail = String::new();
    if account.is_none() {
        let _ = write!(detail, "{object}: ");
    }
    detail.push_str(DROPPED_ALIASES);
    let mut dropped = String::new();
    for (index, alias) in entry.dropped.iter().enumerate() {
        if index > 0 {
            dropped.push_str(", ");
        }
        dropped.push_str(alias.address.as_str());
        dropped.push_str(drop_text(alias.reason));
    }
    let category = match account {
        Some(_) => LossKind::Setting,
        None => LossKind::Directory,
    };
    tx.prepare_cached(CLEAR_DROPPED)?.execute((
        account.map(AccountId::get),
        category.as_str(),
        &detail,
        (!dropped.is_empty()).then_some(&dropped),
    ))?;
    if dropped.is_empty() {
        return Ok(());
    }
    detail.push_str(&dropped);
    let loss = [Loss {
        kind: category,
        detail: detail.into_boxed_str(),
    }];
    match account {
        Some(account) => record_losses(tx, account, &loss, at),
        None => record_project_losses(tx, &loss, at),
    }
}

fn record_conflict(
    tx: &Transaction<'_>,
    kind: &str,
    key: &str,
    conflict: &Conflict,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    tx.prepare_cached(
        "INSERT INTO conflicts (kind, key, reason, detail, at) VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (kind, key) DO UPDATE SET reason = excluded.reason, \
         detail = excluded.detail, at = excluded.at",
    )?
    .execute((
        kind,
        key,
        conflict_code(&conflict.reason),
        conflict_text(conflict),
        at.unix_timestamp(),
    ))?;
    Ok(())
}

pub(crate) const fn drop_text(reason: DropReason) -> &'static str {
    match reason {
        DropReason::Taken => " (already in use on the target)",
        DropReason::OtherProject => " (domain held by another project)",
        DropReason::Refused => " (domain refused by the target)",
        DropReason::Failed => " (domain not created yet; retried)",
    }
}

const fn conflict_code(reason: &ConflictReason) -> &'static str {
    match reason {
        ConflictReason::Exists => "exists",
        ConflictReason::AddressTaken(_) => "addressTaken",
        ConflictReason::KindMismatch => "kindMismatch",
        ConflictReason::IntentUnproven => "intentUnproven",
        ConflictReason::OtherProject => "otherProject",
        ConflictReason::Collides { .. } => "collides",
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/provision/tests.rs"]
mod tests;
