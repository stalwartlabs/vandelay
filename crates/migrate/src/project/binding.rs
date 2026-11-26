/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use rusqlite::{Connection, Transaction, params};

use super::ProjectError;
use crate::jobs::AccountId;
use crate::plan::{CutoverMode, Plan, ProxyPlan, SourcePlan, TargetPlan};

const NO_PROXY: &str = "no proxy";
const BOUND: &str =
    "SELECT bound_target, bound_proxy, bound_source, bound_cutover FROM meta WHERE id = 1";
const BIND: &str = "UPDATE meta SET bound_target = coalesce(bound_target, ?1), \
     bound_proxy = coalesce(bound_proxy, ?2), bound_source = coalesce(bound_source, ?3), \
     bound_cutover = coalesce(bound_cutover, ?4) WHERE id = 1";
const RECORD_INVENTORY: &str = "UPDATE meta SET inventory_source = ?1 \
     WHERE id = 1 AND (bound_source IS NULL OR bound_source IS ?1)";
const OTHER_INVENTORY: &str = "SELECT inventory_source IS NOT NULL AND inventory_source IS NOT ?1 \
     FROM meta WHERE id = 1";
const FOLLOW_MODE: &str = "UPDATE accounts SET mode = ?1 \
     WHERE mode <> ?1 AND (SELECT bound_cutover FROM meta WHERE id = 1) IS NULL RETURNING id";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundSide {
    Target,
    Proxy,
    Source,
    Cutover,
}

impl BoundSide {
    pub(super) fn new_project_for(self) -> &'static str {
        match self {
            BoundSide::Target | BoundSide::Proxy | BoundSide::Source => " for another server",
            BoundSide::Cutover => "",
        }
    }

    fn shown(self, bound: &str) -> Box<str> {
        match self {
            BoundSide::Target => TargetPlan::logged_identity(bound).into(),
            BoundSide::Proxy | BoundSide::Source | BoundSide::Cutover => bound.into(),
        }
    }
}

impl fmt::Display for BoundSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BoundSide::Target => "the target",
            BoundSide::Proxy => "the proxy",
            BoundSide::Source => "the source",
            BoundSide::Cutover => "the cutover mode",
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identities {
    target: Option<Box<str>>,
    proxy: Option<Box<str>>,
    source: Option<Box<str>>,
    cutover: Option<Box<str>>,
}

impl Identities {
    pub fn of(plan: &Plan) -> Identities {
        Identities {
            target: plan
                .target
                .as_ref()
                .map(|target| target.identity(plan.scope)),
            proxy: Some(
                plan.proxy
                    .as_ref()
                    .map_or_else(|| NO_PROXY.into(), ProxyPlan::identity),
            ),
            source: plan.source.as_ref().map(SourcePlan::identity),
            cutover: Some(plan.cutover.mode.as_str().into()),
        }
    }

    pub fn bound(conn: &Connection) -> Result<Identities, ProjectError> {
        Ok(conn.prepare_cached(BOUND)?.query_row([], |row| {
            Ok(Identities {
                target: row.get(0)?,
                proxy: row.get(1)?,
                source: row.get(2)?,
                cutover: row.get(3)?,
            })
        })?)
    }

    pub fn bind(&self, tx: &Transaction<'_>) -> Result<(), ProjectError> {
        tx.prepare_cached(BIND)?.execute(params![
            self.target,
            self.proxy,
            self.source,
            self.cutover
        ])?;
        Ok(())
    }

    pub fn record_inventory(&self, tx: &Transaction<'_>) -> Result<bool, ProjectError> {
        let recorded = tx
            .prepare_cached(RECORD_INVENTORY)?
            .execute([&self.source])?;
        Ok(recorded == 1)
    }

    pub fn other_inventory(&self, conn: &Connection) -> Result<bool, ProjectError> {
        Ok(conn
            .prepare_cached(OTHER_INVENTORY)?
            .query_row([&self.source], |row| row.get(0))?)
    }

    pub(crate) fn check(&self, bound: &Identities) -> Result<(), ProjectError> {
        for ((side, current), (_, bound)) in self.sides().into_iter().zip(bound.sides()) {
            if let Some(bound) = bound
                && current != Some(bound)
            {
                return Err(ProjectError::SideBound {
                    side,
                    bound: side.shown(bound),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn check_edit(
        &self,
        before: &Identities,
        bound: &Identities,
    ) -> Result<(), ProjectError> {
        self.check(bound).or_else(|refused| {
            let mut restored = false;
            let sides = self
                .sides()
                .into_iter()
                .zip(before.sides())
                .zip(bound.sides());
            for (((_, after), (_, before)), (_, bound)) in sides {
                if bound.is_none() {
                    continue;
                }
                if after == bound {
                    restored |= before != bound;
                } else if after != before {
                    return Err(refused);
                }
            }
            if restored { Ok(()) } else { Err(refused) }
        })
    }

    fn sides(&self) -> [(BoundSide, Option<&str>); 4] {
        [
            (BoundSide::Target, self.target.as_deref()),
            (BoundSide::Proxy, self.proxy.as_deref()),
            (BoundSide::Source, self.source.as_deref()),
            (BoundSide::Cutover, self.cutover.as_deref()),
        ]
    }
}

pub(crate) fn follow_mode(
    tx: &Transaction<'_>,
    mode: CutoverMode,
) -> Result<Vec<AccountId>, ProjectError> {
    let mut follow = tx.prepare_cached(FOLLOW_MODE)?;
    let ids = follow.query_map([mode.as_str()], |row| row.get(0).map(AccountId::new))?;
    Ok(ids.collect::<Result<_, _>>()?)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/project/binding/tests.rs"]
mod tests;
