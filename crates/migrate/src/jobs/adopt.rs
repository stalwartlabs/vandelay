/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::{mem, slice};

use rusqlite::{OptionalExtension, Transaction};
use serde::Deserialize;
use vandelay_connect::model::{Loss, LossKind};
use vandelay_engine::error::Error;
use vandelay_stalwart::client::XClient;
use vandelay_stalwart::error::StalwartError;
use vandelay_stalwart::provision::desired::EmailAddress;
use vandelay_stalwart::provision::{ObjectKind, ProvisionKey};
use vandelay_stalwart::wire::JmapId;
use vandelay_stalwart::wire::account::{Account, AccountFilter, AccountType};
use vandelay_stalwart::wire::domain::{Domain, DomainFilter};

use crate::jobs::AccountId;
use crate::plan::{AccountSelector, Plan, Scope};
use crate::project::ProjectError;
use crate::scheduler::{Adoption, Snapshot, Watched, account_kind, drifted};

const ACCOUNT_PROPERTIES: &[&str] = &["id", "@type", "name", "domainId"];
const DOMAIN_PROPERTIES: &[&str] = &["id", "name"];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    id: JmapId,
    #[serde(rename = "@type")]
    kind: AccountType,
    name: Box<str>,
    domain_id: JmapId,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AdoptError {
    #[error(
        "target.account names no user account on Stalwart: {0}; create that account on Stalwart first, or clear the target account so that vandelay creates one"
    )]
    NotFound(Box<str>),
    #[error("target.account names {count} accounts on Stalwart: {name}; name it by id")]
    Ambiguous { name: Box<str>, count: usize },
    #[error("target.account {0}: Stalwart answered an address that is not valid")]
    Address(Box<str>),
    #[error("target.account adopts a user account, but the source principal {address} is a {kind}")]
    Kind { address: Box<str>, kind: Box<str> },
    #[error(
        "target.account names {address}, which is already the target of the source principal {holder}; name another account, or leave {holder} out"
    )]
    Held { address: Box<str>, holder: Box<str> },
    #[error(
        "the account target.account names changed on Stalwart while provisioning was planned; the next attempt plans again"
    )]
    Moved,
    #[error(transparent)]
    Stalwart(#[from] StalwartError),
}

pub(crate) enum Settled {
    Ready,
    Drift,
    Held(AdoptError),
}

pub(crate) enum Named {
    Unchanged,
    Kept(AccountId, Loss),
    Retarget(Retarget),
}

impl AccountSelector {
    fn text(&self) -> &str {
        match self {
            AccountSelector::Name(text) | AccountSelector::Id(text) => text,
        }
    }

    fn names(&self, target: &EmailAddress, id: Option<&JmapId>) -> bool {
        match self {
            AccountSelector::Id(wanted) => id.is_some_and(|id| id.0 == **wanted),
            AccountSelector::Name(name) if name.contains('@') => {
                EmailAddress::parse(name).is_ok_and(|named| named == *target)
            }
            AccountSelector::Name(name) => name.to_lowercase() == target.local(),
        }
    }
}

impl Snapshot {
    pub(crate) fn adopt_named(
        &mut self,
        plan: &Plan,
        client: &XClient,
    ) -> Result<Named, AdoptError> {
        let (Scope::Account, Some(selector), [account]) = (
            plan.scope,
            plan.target_account(),
            self.accounts.as_mut_slice(),
        ) else {
            return Ok(Named::Unchanged);
        };
        if let Some(recorded) = self.ledger.get(&ProvisionKey::new(
            ObjectKind::User,
            account.target.as_str(),
        )) {
            let id = recorded.origin.target().map(|(id, _)| id);
            return Ok(if id.is_none() || selector.names(&account.target, id) {
                Named::Unchanged
            } else {
                Named::Kept(
                    account.id,
                    Loss {
                        kind: LossKind::Directory,
                        detail: format!(
                            "{}: target address stays {} because it is already provisioned; target.account {} is not applied",
                            account.principal.address.as_str(),
                            account.target.as_str(),
                            selector.text()
                        )
                        .into_boxed_str(),
                    },
                )
            });
        }
        if account_kind(&account.principal.kind) != ObjectKind::User {
            return Err(AdoptError::Kind {
                address: account.principal.address.as_str().into(),
                kind: account.principal.kind.clone(),
            });
        }
        let (id, address) = resolve(client, selector)?;
        self.ledger
            .adopt(ProvisionKey::new(ObjectKind::User, address.as_str()));
        let placeholder = mem::replace(&mut account.target, address.clone());
        Ok(Named::Retarget(Retarget {
            account: account.id,
            id,
            placeholder,
            address,
        }))
    }
}

fn resolve(
    client: &XClient,
    selector: &AccountSelector,
) -> Result<(JmapId, EmailAddress), AdoptError> {
    let wanted = selector.text();
    let not_found = || AdoptError::NotFound(wanted.into());
    let named;
    let lowered;
    let (ids, local) = match selector {
        AccountSelector::Id(id) => (vec![JmapId(id.to_string())], None),
        AccountSelector::Name(name) if name.contains('@') => {
            named = EmailAddress::parse(name).map_err(|_| not_found())?;
            let mut ids = Vec::new();
            for domain_id in client.query::<Domain>(&DomainFilter {
                name: Some(named.domain().as_str()),
                ..DomainFilter::default()
            })? {
                ids.extend(client.query::<Account>(&AccountFilter {
                    kind: Some(AccountType::User),
                    name: Some(named.local()),
                    domain_id: Some(&domain_id.0),
                    ..AccountFilter::default()
                })?);
            }
            (ids, Some(named.local()))
        }
        AccountSelector::Name(name) => {
            lowered = name.to_lowercase();
            (
                client.query::<Account>(&AccountFilter {
                    kind: Some(AccountType::User),
                    name: Some(&lowered),
                    ..AccountFilter::default()
                })?,
                Some(lowered.as_str()),
            )
        }
    };
    let rows: Vec<Row> = if ids.is_empty() {
        Vec::new()
    } else {
        client.get_as::<Account, Row>(&ids, Some(ACCOUNT_PROPERTIES))?
    };
    let mut users = rows.into_iter().filter(|row| {
        row.kind == AccountType::User
            && local.is_none_or(|local| row.name.eq_ignore_ascii_case(local))
    });
    let row = match (users.next(), users.next()) {
        (Some(row), None) => row,
        (None, _) => return Err(not_found()),
        (Some(_), Some(_)) => {
            return Err(AdoptError::Ambiguous {
                name: wanted.into(),
                count: 2 + users.count(),
            });
        }
    };
    let domain = client
        .get::<Domain>(slice::from_ref(&row.domain_id), Some(DOMAIN_PROPERTIES))?
        .into_iter()
        .next()
        .ok_or_else(not_found)?;
    let mut address = String::with_capacity(row.name.len() + 1 + domain.name.len());
    address.push_str(&row.name);
    address.push('@');
    address.push_str(&domain.name);
    let address = EmailAddress::parse(&address).map_err(|_| AdoptError::Address(wanted.into()))?;
    Ok((row.id, address))
}

pub(crate) struct Retarget {
    account: AccountId,
    id: JmapId,
    placeholder: EmailAddress,
    address: EmailAddress,
}

impl Retarget {
    pub(crate) fn confirm(&self, adopted: &[Adoption]) -> Result<(), AdoptError> {
        if adopted
            .iter()
            .any(|adoption| adoption.account == Some(self.account) && adoption.id == self.id)
        {
            Ok(())
        } else {
            Err(AdoptError::Moved)
        }
    }

    pub(crate) fn settle(
        retarget: Option<&Retarget>,
        tx: &Transaction<'_>,
        watched: &[Watched],
    ) -> Result<Settled, ProjectError> {
        if let Some(retarget) = retarget {
            if let Some(holder) = retarget.holder(tx)? {
                return Ok(Settled::Held(AdoptError::Held {
                    address: retarget.address.as_str().into(),
                    holder,
                }));
            }
            if !retarget.apply(tx)? {
                retarget.unmoved(tx)?;
                return Ok(Settled::Drift);
            }
        }
        if !drifted(tx, watched)? {
            return Ok(Settled::Ready);
        }
        if let Some(retarget) = retarget {
            retarget.revert(tx)?;
        }
        Ok(Settled::Drift)
    }

    fn holder(&self, tx: &Transaction<'_>) -> Result<Option<Box<str>>, ProjectError> {
        Ok(tx
            .prepare_cached(
                "SELECT p.address FROM accounts c JOIN principals p ON p.id = c.principal \
                 WHERE lower(c.target_address) = ?2 AND c.id <> ?1",
            )?
            .query_row((self.account.get(), self.address.as_str()), |row| {
                row.get::<_, String>(0)
            })
            .optional()?
            .map(String::into_boxed_str))
    }

    fn apply(&self, tx: &Transaction<'_>) -> Result<bool, ProjectError> {
        self.write(tx, &self.placeholder, &self.address)
    }

    fn revert(&self, tx: &Transaction<'_>) -> Result<(), ProjectError> {
        if self.write(tx, &self.address, &self.placeholder)? {
            Ok(())
        } else {
            Err(ProjectError::StateMalformed {
                what: "accounts.target_address",
            })
        }
    }

    fn unmoved(&self, tx: &Transaction<'_>) -> Result<(), ProjectError> {
        let stored: Option<String> = tx
            .prepare_cached("SELECT target_address FROM accounts WHERE id = ?1")?
            .query_row([self.account.get()], |row| row.get(0))
            .optional()?;
        match stored.as_deref().map(EmailAddress::parse) {
            Some(Ok(stored)) if stored == self.placeholder => Err(ProjectError::StateMalformed {
                what: "accounts.target_address",
            }),
            _ => Ok(()),
        }
    }

    fn write(
        &self,
        tx: &Transaction<'_>,
        from: &EmailAddress,
        to: &EmailAddress,
    ) -> Result<bool, ProjectError> {
        Ok(tx
            .prepare_cached(
                "UPDATE accounts SET target_address = ?3 WHERE id = ?1 AND target_address = ?2",
            )?
            .execute((self.account.get(), from.as_str(), to.as_str()))?
            == 1)
    }
}

impl From<AdoptError> for Error {
    fn from(error: AdoptError) -> Error {
        match error {
            AdoptError::Stalwart(error) => super::provision::stalwart_error(error),
            error @ AdoptError::Moved => Error::Partial(error.to_string()),
            error @ (AdoptError::NotFound(_)
            | AdoptError::Ambiguous { .. }
            | AdoptError::Address(_)
            | AdoptError::Kind { .. }
            | AdoptError::Held { .. }) => Error::Usage(error.to_string()),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/adopt/tests.rs"]
mod tests;
