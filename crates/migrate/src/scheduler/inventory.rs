/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt;

use rusqlite::{OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use vandelay_connect::model::{
    Domain, Inventory, Loss, LossKind, Membership, PasswordSource, Principal, PrincipalKind,
};
use vandelay_stalwart::provision::ObjectKind;
use vandelay_stalwart::provision::desired::EmailAddress;
use vandelay_stalwart::wire::account::{Booking, ResourceKind};

use super::schedule::Schedules;
use super::store::{Account, hold_json, state_code, to_json};
use crate::jobs::{AccountId, JobEvent, JobState};
use crate::plan::Plan;
use crate::project::ProjectError;
use crate::state::losses::replace_inventory_losses;

const DOMAIN_DISCOVERED: &str = "discovered";
const HASH_UNKNOWN: &str = "unknown";
const DELEGATED: &str = "delegated";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceExtras {
    pub kind: ResourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub booking: Option<Booking>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PrincipalExtras {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<ResourceExtras>,
}

impl PrincipalExtras {
    fn of(kind: &PrincipalKind) -> PrincipalExtras {
        PrincipalExtras {
            resource: match kind {
                PrincipalKind::Resource {
                    kind,
                    capacity,
                    booking,
                } => Some(ResourceExtras {
                    kind: *kind,
                    capacity: *capacity,
                    booking: *booking,
                }),
                _ => None,
            },
        }
    }

    pub fn account_kind(&self, code: &str) -> Result<PrincipalKind, ProjectError> {
        match KindCode::parse(code) {
            Some(KindCode::User) => Ok(PrincipalKind::User),
            Some(KindCode::Shared) => Ok(PrincipalKind::Shared),
            Some(KindCode::Group) => Ok(PrincipalKind::Group { has_mailbox: true }),
            Some(KindCode::List) => Ok(PrincipalKind::List {
                recipients: Vec::new(),
            }),
            Some(KindCode::Contact) => Ok(PrincipalKind::Contact),
            Some(KindCode::Resource) => self
                .resource
                .as_ref()
                .map(|resource| PrincipalKind::Resource {
                    kind: resource.kind,
                    capacity: resource.capacity,
                    booking: resource.booking,
                })
                .ok_or(ProjectError::StateMalformed {
                    what: "principals.extras",
                }),
            None => Err(ProjectError::StateMalformed {
                what: "principals.kind",
            }),
        }
    }
}

macro_rules! principal_kinds {
    ($($variant:ident => $code:literal, $pattern:pat, $object:ident;)+) => {
        #[derive(Clone, Copy)]
        pub(crate) enum KindCode {
            $($variant,)+
        }

        impl KindCode {
            pub(crate) const fn of(kind: &PrincipalKind) -> KindCode {
                match kind {
                    $($pattern => KindCode::$variant,)+
                }
            }

            pub(crate) fn parse(code: &str) -> Option<KindCode> {
                hashify::map!(code.as_bytes(), KindCode, $($code => KindCode::$variant,)+)
                    .copied()
            }

            pub(crate) const fn as_str(self) -> &'static str {
                match self {
                    $(KindCode::$variant => $code,)+
                }
            }

            pub(crate) const fn object_kind(self) -> ObjectKind {
                match self {
                    $(KindCode::$variant => ObjectKind::$object,)+
                }
            }
        }
    };
}

principal_kinds! {
    User => "user", PrincipalKind::User, User;
    Shared => "shared", PrincipalKind::Shared, Group;
    Resource => "resource", PrincipalKind::Resource { .. }, Resource;
    Group => "group", PrincipalKind::Group { .. }, Group;
    List => "list", PrincipalKind::List { .. }, User;
    Contact => "contact", PrincipalKind::Contact, User;
}

#[derive(Serialize)]
pub(crate) struct ItemCounts {
    pub(crate) total: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub changed: Vec<AccountId>,
    pub added: u32,
    pub gone: u32,
    pub back: u32,
}

pub(crate) const fn kind_code(kind: &PrincipalKind) -> &'static str {
    KindCode::of(kind).as_str()
}

const fn has_mailbox(kind: &PrincipalKind) -> bool {
    match kind {
        PrincipalKind::User | PrincipalKind::Shared | PrincipalKind::Resource { .. } => true,
        PrincipalKind::Group { has_mailbox } => *has_mailbox,
        PrincipalKind::List { .. } | PrincipalKind::Contact => false,
    }
}

fn password_scheme(password: PasswordSource) -> Option<&'static str> {
    match password {
        PasswordSource::Hash {
            scheme: Some(scheme),
        } => Some(scheme.as_str()),
        PasswordSource::Hash { scheme: None } => Some(HASH_UNKNOWN),
        PasswordSource::Delegated => Some(DELEGATED),
        PasswordSource::None => None,
    }
}

fn sql_int(value: u64) -> Option<i64> {
    i64::try_from(value).ok()
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Retargeted {
    pub changed: Vec<AccountId>,
    pub refused: Vec<Loss>,
}

type Overrides<'a> = HashMap<&'a str, &'a EmailAddress>;

impl Plan {
    fn target_overrides(&self) -> Overrides<'_> {
        self.accounts
            .iter()
            .filter_map(|account| Some((account.address.as_str(), account.target.as_ref()?)))
            .collect()
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Refusals<'a> {
    All,
    ChangedSince(&'a Plan),
}

enum Reported<'a> {
    All,
    Only(HashSet<&'a str>),
}

impl Reported<'_> {
    fn includes(&self, address: &str) -> bool {
        match self {
            Reported::All => true,
            Reported::Only(addresses) => addresses.contains(address),
        }
    }
}

pub fn retarget(
    tx: &Transaction<'_>,
    plan: &Plan,
    refusals: Refusals<'_>,
) -> Result<Retargeted, ProjectError> {
    let wanted = plan.target_overrides();
    let reported = match refusals {
        Refusals::All => Reported::All,
        Refusals::ChangedSince(before) => {
            let before = before.target_overrides();
            Reported::Only(
                wanted
                    .iter()
                    .filter(|(address, target)| before.get(*address) != Some(*target))
                    .map(|(address, _)| *address)
                    .chain(
                        before
                            .keys()
                            .filter(|address| !wanted.contains_key(*address))
                            .copied(),
                    )
                    .collect(),
            )
        }
    };
    retarget_with(tx, &wanted, &reported)
}

struct Wanted {
    id: AccountId,
    state: JobState,
    current: String,
    address: String,
    target: String,
}

fn retarget_with(
    tx: &Transaction<'_>,
    overrides: &Overrides<'_>,
    reported: &Reported<'_>,
) -> Result<Retargeted, ProjectError> {
    let mut wanted = Vec::new();
    {
        let mut select = tx.prepare_cached(
            "SELECT c.id, c.state, c.target_address, p.address, p.target_address \
             FROM accounts c JOIN principals p ON p.id = c.principal",
        )?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let text = |index| row.get_ref(index)?.as_str().map_err(rusqlite::Error::from);
            let current = text(2)?;
            let address = text(3)?;
            let target = match overrides.get(address) {
                Some(target) => target.as_str(),
                None => row
                    .get_ref(4)?
                    .as_str_or_null()
                    .map_err(rusqlite::Error::from)?
                    .unwrap_or(address),
            };
            if target != current {
                wanted.push(Wanted {
                    id: AccountId::new(row.get(0)?),
                    state: state_code(text(1)?)?,
                    current: current.to_owned(),
                    address: address.to_owned(),
                    target: target.to_owned(),
                });
            }
        }
    }
    let mut retargeted = Retargeted::default();
    let mut pending = Vec::with_capacity(wanted.len());
    for wanted in wanted {
        let frozen = wanted.state.holds_target()
            || tx
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM provisioned WHERE lower(key) = lower(?1) \
                     AND kind IN ('user', 'group', 'resource'))",
                )?
                .query_row([wanted.current.as_str()], |row| row.get(0))?;
        if frozen {
            let Wanted {
                address,
                current,
                target,
                ..
            } = &wanted;
            if reported.includes(address) {
                retargeted.refused.push(directory_loss(format_args!(
                    "{address}: target address stays {current} because it is already provisioned; {target} is not applied"
                )));
            }
        } else {
            pending.push(wanted);
        }
    }
    let mut update =
        tx.prepare_cached("UPDATE OR IGNORE accounts SET target_address = ?2 WHERE id = ?1")?;
    loop {
        let before = pending.len();
        let mut failed = None;
        pending.retain(
            |wanted| match update.execute((wanted.id.get(), wanted.target.as_str())) {
                Ok(0) => true,
                Ok(_) => {
                    retargeted.changed.push(wanted.id);
                    false
                }
                Err(error) => {
                    failed.get_or_insert(error);
                    true
                }
            },
        );
        if let Some(error) = failed {
            return Err(error.into());
        }
        if pending.is_empty() || pending.len() == before {
            break;
        }
    }
    for Wanted {
        address,
        current,
        target,
        ..
    } in pending
    {
        if !reported.includes(&address) {
            continue;
        }
        let holder = holder(tx, &target)?;
        retargeted.refused.push(directory_loss(format_args!(
            "{address} maps to the target address {target}, which {holder} already uses; it keeps {current}"
        )));
    }
    Ok(retargeted)
}

fn holder(tx: &Transaction<'_>, target: &str) -> Result<String, ProjectError> {
    Ok(tx
        .prepare_cached(
            "SELECT p.address FROM accounts c JOIN principals p ON p.id = c.principal \
             WHERE c.target_address = ?1",
        )?
        .query_row([target], |row| row.get(0))
        .optional()?
        .unwrap_or_else(|| target.to_owned()))
}

fn directory_loss(detail: fmt::Arguments<'_>) -> Loss {
    Loss {
        kind: LossKind::Directory,
        detail: fmt::format(detail).into_boxed_str(),
    }
}

pub fn record_inventory(
    tx: &Transaction<'_>,
    inventory: &Inventory,
    plan: &Plan,
    at: OffsetDateTime,
) -> Result<Recorded, ProjectError> {
    let mut recorder = Recorder {
        tx,
        at,
        schedules: Schedules::of(&plan.cutover),
        mode: plan.cutover.mode.as_str(),
        overrides: plan.target_overrides(),
        touched: HashSet::with_capacity(inventory.principals.len()),
        recorded: Recorded::default(),
        losses: Vec::new(),
    };
    recorder.clear_domain_claims()?;
    for domain in &inventory.domains {
        recorder.domain(domain)?;
    }
    let mut ids = HashMap::with_capacity(inventory.principals.len());
    let mut fresh = Vec::new();
    for principal in &inventory.principals {
        if ids.contains_key(principal.address.as_str()) {
            recorder.loss(format_args!(
                "{} is listed more than once in the source directory; only the first entry is kept",
                principal.address.as_str()
            ));
            continue;
        }
        let id = recorder.principal(principal)?;
        ids.insert(principal.address.as_str(), id);
        recorder.touched.insert(id);
        if !recorder.existing(id)? && has_mailbox(&principal.kind) {
            fresh.push((id, principal));
        }
    }
    let Retargeted { changed, refused } = retarget_with(tx, &recorder.overrides, &Reported::All)?;
    recorder.recorded.changed.extend(changed);
    recorder.losses.extend(refused);
    for (id, principal) in fresh {
        recorder.account(id, principal)?;
    }
    recorder.members(inventory, &ids)?;
    recorder.vanished()?;
    let Recorder {
        mut losses,
        mut recorded,
        ..
    } = recorder;
    recorded.changed.sort_unstable();
    recorded.changed.dedup();
    if losses.is_empty() {
        replace_inventory_losses(tx, &inventory.losses, at)?;
    } else {
        losses.extend_from_slice(&inventory.losses);
        replace_inventory_losses(tx, &losses, at)?;
    }
    Ok(recorded)
}

struct Recorder<'a, 'c> {
    tx: &'a Transaction<'c>,
    at: OffsetDateTime,
    schedules: Schedules,
    mode: &'static str,
    overrides: Overrides<'a>,
    touched: HashSet<i64>,
    recorded: Recorded,
    losses: Vec<Loss>,
}

impl<'a> Recorder<'a, '_> {
    fn clear_domain_claims(&self) -> Result<(), ProjectError> {
        self.tx
            .prepare_cached(
                "UPDATE domains SET catch_all = NULL, dkim_selectors = '[]' \
                 WHERE catch_all IS NOT NULL OR dkim_selectors != '[]'",
            )?
            .execute([])?;
        Ok(())
    }

    fn domain(&self, domain: &Domain) -> Result<(), ProjectError> {
        self.tx
            .prepare_cached(
                "INSERT INTO domains (source, target, aliases, dkim_selectors, state, catch_all) \
                 VALUES (?1, ?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT (source) DO UPDATE SET aliases = excluded.aliases, \
                 dkim_selectors = excluded.dkim_selectors, catch_all = excluded.catch_all",
            )?
            .execute((
                domain.name.as_str(),
                to_json(&domain.aliases.as_slice(), "domains.aliases")?,
                to_json(&domain.dkim_selectors.as_slice(), "domains.dkim_selectors")?,
                DOMAIN_DISCOVERED,
                domain.catch_all.as_ref().map(EmailAddress::as_str),
            ))?;
        Ok(())
    }

    fn principal(&self, principal: &Principal) -> Result<i64, ProjectError> {
        let aliases = to_json(&principal.aliases.as_slice(), "principals.aliases")?;
        let login_forms = to_json(&principal.login_forms.as_slice(), "principals.login_forms")?;
        let items = principal
            .items
            .map(|total| to_json(&ItemCounts { total }, "principals.item_counts"))
            .transpose()?;
        let extras = to_json(&PrincipalExtras::of(&principal.kind), "principals.extras")?;
        let values = (
            kind_code(&principal.kind),
            principal.address.as_str(),
            principal.display.as_deref(),
            principal.size.and_then(sql_int),
            items.as_deref(),
            aliases.as_str(),
            login_forms.as_str(),
            password_scheme(principal.password),
            principal.disabled,
            self.at.unix_timestamp(),
            principal.target.as_ref().map(EmailAddress::as_str),
            principal.quota.and_then(sql_int),
            extras.as_str(),
        );
        let updated: Option<i64> = self
            .tx
            .prepare_cached(
                "UPDATE principals SET kind = ?1, display_name = ?3, size = ?4, \
                 item_counts = ?5, aliases = ?6, login_forms = ?7, password_scheme = ?8, \
                 disabled = ?9, seen_at = ?10, target_address = ?11, quota = ?12, extras = ?13 \
                 WHERE address = ?2 RETURNING id",
            )?
            .query_row(values, |row| row.get(0))
            .optional()?;
        if let Some(id) = updated {
            return Ok(id);
        }
        self.tx
            .prepare_cached(
                "INSERT INTO principals (kind, address, display_name, size, item_counts, \
                 aliases, login_forms, password_scheme, disabled, seen_at, target_address, quota, \
                 extras) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?
            .execute(values)?;
        Ok(self.tx.last_insert_rowid())
    }

    fn existing(&mut self, principal_id: i64) -> Result<bool, ProjectError> {
        let existing: Option<(i64, String)> = self
            .tx
            .prepare_cached("SELECT id, hold FROM accounts WHERE principal = ?1")?
            .query_row([principal_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((id, hold)) = existing else {
            return Ok(false);
        };
        let id = AccountId::new(id);
        if hold_json(&hold)?.source_gone
            && let Some(account) = Account::load(self.tx, id)?
            && account
                .transition(self.tx, JobEvent::Reappeared, self.schedules, self.at)?
                .is_ok()
        {
            self.recorded.back += 1;
            self.recorded.changed.push(id);
        }
        Ok(true)
    }

    fn account(&mut self, principal_id: i64, principal: &Principal) -> Result<(), ProjectError> {
        let target = self
            .overrides
            .get(principal.address.as_str())
            .copied()
            .or(principal.target.as_ref())
            .unwrap_or(&principal.address);
        let inserted = self
            .tx
            .prepare_cached(
                "INSERT INTO accounts (principal, target_address, mode, state) \
                 VALUES (?1, ?2, coalesce((SELECT bound_cutover FROM meta WHERE id = 1), ?3), ?4) \
                 ON CONFLICT (target_address) DO NOTHING",
            )?
            .execute((
                principal_id,
                target.as_str(),
                self.mode,
                JobState::Discovered.name(),
            ))?;
        if inserted == 0 {
            let holder = holder(self.tx, target.as_str())?;
            let address = principal.address.as_str();
            self.loss(format_args!(
                "{address} maps to the target address {}, which {holder} already uses; {address} is not migrated",
                target.as_str()
            ));
            return Ok(());
        }
        self.recorded.added += 1;
        self.recorded
            .changed
            .push(AccountId::new(self.tx.last_insert_rowid()));
        Ok(())
    }

    fn members(
        &mut self,
        inventory: &Inventory,
        ids: &HashMap<&str, i64>,
    ) -> Result<(), ProjectError> {
        let mut clear = self
            .tx
            .prepare_cached("DELETE FROM members WHERE principal = ?1")?;
        for &id in ids.values() {
            clear.execute([id])?;
        }
        let mut insert = self
            .tx
            .prepare_cached("INSERT OR IGNORE INTO members (principal, member) VALUES (?1, ?2)")?;
        let recipients = inventory.principals.iter().flat_map(|principal| {
            let recipients = match &principal.kind {
                PrincipalKind::List { recipients } => recipients.as_slice(),
                _ => &[],
            };
            recipients.iter().map(|member| (&principal.address, member))
        });
        let memberships = inventory
            .memberships
            .iter()
            .map(|Membership { group, member }| (group, member));
        for (group, member) in recipients.chain(memberships) {
            match ids.get(group.as_str()) {
                Some(&id) => {
                    insert.execute((id, member.as_str()))?;
                }
                None => self.loss(format_args!(
                    "{} is listed as a member of {}, which is not in the inventory",
                    member.as_str(),
                    group.as_str()
                )),
            }
        }
        Ok(())
    }

    fn vanished(&mut self) -> Result<(), ProjectError> {
        let mut gone = Vec::new();
        {
            let mut select = self
                .tx
                .prepare_cached("SELECT id, principal, hold FROM accounts")?;
            let mut rows = select.query([])?;
            while let Some(row) = rows.next()? {
                if !self.touched.contains(&row.get::<_, i64>(1)?)
                    && !hold_json(row.get_ref(2)?.as_str().map_err(rusqlite::Error::from)?)?
                        .source_gone
                {
                    gone.push(AccountId::new(row.get(0)?));
                }
            }
        }
        for id in gone {
            if let Some(account) = Account::load(self.tx, id)?
                && account
                    .transition(self.tx, JobEvent::Vanished, self.schedules, self.at)?
                    .is_ok()
            {
                self.recorded.gone += 1;
                self.recorded.changed.push(id);
            }
        }
        Ok(())
    }

    fn loss(&mut self, detail: fmt::Arguments<'_>) {
        self.losses.push(directory_loss(detail));
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/inventory/tests.rs"]
mod tests;
