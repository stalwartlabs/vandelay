/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::Row;
use serde::de::DeserializeOwned;
use vandelay_engine::sync::SummaryType;

use crate::flow::view::TypeCountRow;
use crate::flow::wire::TypeKey;
use crate::jobs::{AccountId, CopyPhase, CopySummary, VerifyDetail, VerifyStatus};
use crate::project::ProjectError;

use super::OpsCtx;

const COPIES: &str = "SELECT json_extract(t.kind, '$.type') = 'catchUp', a.summary FROM attempts a \
     JOIN tasks t ON t.id = a.task_id \
     WHERE t.account_id = ?1 AND a.summary IS NOT NULL AND a.outcome IN ('ok', 'partial') \
     AND json_extract(t.kind, '$.type') IN ('archive', 'export', 'catchUp') ORDER BY a.id DESC";
const VERIFIED: &str = "SELECT a.summary FROM attempts a JOIN tasks t ON t.id = a.task_id \
     WHERE t.account_id = ?1 AND a.verdict IS NOT NULL AND a.summary IS NOT NULL \
     ORDER BY a.id DESC LIMIT 1";

#[derive(Default)]
struct Phases {
    import: Option<CopyPhase>,
    export: Option<CopyPhase>,
    caught_up: Vec<CopyPhase>,
}

impl OpsCtx<'_> {
    pub(super) fn type_counts(&self, id: AccountId) -> Result<Vec<TypeCountRow>, ProjectError> {
        let phases = self.latest_phases(id)?;
        let mut counts: Vec<TypeCountRow> = phases
            .import
            .iter()
            .flat_map(|phase| &phase.types)
            .map(|row| TypeCountRow {
                archived: row.archived,
                failed: row.failed,
                ..TypeCountRow::new(row.ty)
            })
            .collect();
        for row in phases.export.iter().flat_map(|phase| &phase.types) {
            let Some(shown) = shown(&mut counts, row.ty) else {
                continue;
            };
            shown.created = shown.created.saturating_add(row.created);
            shown.present = shown
                .present
                .saturating_add(row.updated)
                .saturating_add(row.skipped);
            shown.failed = shown.failed.saturating_add(row.failed);
        }
        for row in phases.caught_up.iter().flat_map(|phase| &phase.types) {
            if let Some(shown) = shown(&mut counts, row.ty) {
                shown.created = shown.created.saturating_add(row.created);
            }
        }
        if let Some(verified) = self
            .conn
            .prepare_cached(VERIFIED)?
            .query([id.get()])?
            .next()?
            .map(|row| summary::<VerifyDetail>(row, 0))
            .transpose()?
        {
            for row in verified
                .types
                .iter()
                .filter(|row| matches!(row.status, VerifyStatus::Compared))
            {
                let ty = TypeKey(SummaryType::Object(row.ty.0));
                if let Some(shown) = counts.iter_mut().find(|shown| shown.ty == ty) {
                    shown.target = Some(row.target);
                }
            }
        }
        counts.sort_unstable_by_key(|row| row.ty.0.index());
        Ok(counts)
    }

    fn latest_phases(&self, id: AccountId) -> Result<Phases, ProjectError> {
        let mut select = self.conn.prepare_cached(COPIES)?;
        let mut rows = select.query([id.get()])?;
        let mut phases = Phases::default();
        while phases.import.is_none() || phases.export.is_none() {
            let Some(row) = rows.next()? else {
                break;
            };
            let catch_up: bool = row.get(0)?;
            let found: CopySummary = summary(row, 1)?;
            phases.import = phases.import.or(found.import);
            match found.export {
                Some(phase) if catch_up && phases.export.is_none() => phases.caught_up.push(phase),
                export => phases.export = phases.export.or(export),
            }
        }
        Ok(phases)
    }
}

fn shown(counts: &mut Vec<TypeCountRow>, ty: TypeKey) -> Option<&mut TypeCountRow> {
    match counts.iter().position(|shown| shown.ty == ty) {
        Some(index) => counts.get_mut(index),
        None => {
            counts.push(TypeCountRow::new(ty));
            counts.last_mut()
        }
    }
}

fn summary<T: DeserializeOwned>(row: &Row<'_>, column: usize) -> Result<T, ProjectError> {
    let malformed = || ProjectError::StateMalformed {
        what: "attempts.summary",
    };
    let text = row.get_ref(column)?.as_str().map_err(|_| malformed())?;
    serde_json::from_str(text).map_err(|_| malformed())
}
