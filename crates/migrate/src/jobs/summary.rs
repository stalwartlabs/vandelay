/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use vandelay_engine::sync::{Summary, SummaryType, TypeCounts};

use super::verify::VerifyDetail;
use crate::flow::api::{FinishStep, StoredFinishStep};
use crate::flow::wire::TypeKey;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AttemptSummary {
    Finish(FinishReport),
    Verify(VerifyDetail),
    Copy(CopySummary),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopySummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<CopyPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<CopyPhase>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyPhase {
    pub types: Vec<CopyRow>,
    pub retries: u64,
    pub retry_after_sleeps: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyRow {
    #[serde(rename = "type")]
    pub ty: TypeKey,
    pub created: u64,
    pub fetched: u64,
    pub updated: u64,
    pub deleted: u64,
    pub skipped: u64,
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub late_old: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<u64>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl CopyRow {
    fn new(ty: SummaryType, counts: &TypeCounts) -> CopyRow {
        CopyRow {
            ty: TypeKey(ty),
            created: counts.created,
            fetched: counts.fetched,
            updated: counts.updated,
            deleted: counts.deleted,
            skipped: counts.skipped,
            failed: counts.failed,
            late_old: counts.late_old,
            archived: None,
        }
    }
}

impl From<&Summary> for CopyPhase {
    fn from(summary: &Summary) -> CopyPhase {
        let mut types: Vec<CopyRow> = summary
            .per_type
            .iter()
            .map(|(ty, counts)| CopyRow::new(*ty, counts))
            .collect();
        for &(ty, count) in &summary.archived {
            let ty = SummaryType::Object(ty);
            match types.iter_mut().find(|row| row.ty.0 == ty) {
                Some(row) => row.archived = Some(count),
                None => types.push(CopyRow {
                    archived: Some(count),
                    ..CopyRow::new(ty, &TypeCounts::default())
                }),
            }
        }
        types.sort_unstable_by_key(|row| row.ty.0.index());
        CopyPhase {
            types,
            retries: summary.retries_observed,
            retry_after_sleeps: summary.retry_after_sleeps,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishReport {
    #[serde(deserialize_with = "StoredStepReport::kept")]
    pub steps: Vec<StepReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepReport {
    pub step: FinishStep,
    pub outcome: StepOutcome,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<Box<str>>,
}

#[derive(Deserialize)]
struct StoredStepReport {
    step: StoredFinishStep,
    outcome: StepOutcome,
    count: u32,
    #[serde(default)]
    notes: Vec<Box<str>>,
}

impl StoredStepReport {
    fn kept<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<StepReport>, D::Error> {
        struct Kept;

        impl<'de> Visitor<'de> for Kept {
            type Value = Vec<StepReport>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of finish step reports")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<StepReport>, A::Error> {
                let mut steps = Vec::with_capacity(FinishStep::ALL.len());
                while let Some(stored) = seq.next_element::<StoredStepReport>()? {
                    if let StoredFinishStep::Step(step) = stored.step {
                        steps.push(StepReport {
                            step,
                            outcome: stored.outcome,
                            count: stored.count,
                            notes: stored.notes,
                        });
                    }
                }
                Ok(steps)
            }
        }

        deserializer.deserialize_seq(Kept)
    }
}

named_enum!(StepOutcome {
    Done => "done",
    Skipped => "skipped",
    Failed => "failed",
});

impl FinishReport {
    pub fn failed(&self) -> bool {
        self.steps
            .iter()
            .any(|step| step.outcome == StepOutcome::Failed)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/summary/tests.rs"]
mod tests;
