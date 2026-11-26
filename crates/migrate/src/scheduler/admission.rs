/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;

use rusqlite::Transaction;

use crate::plan::PlanFingerprint;
use crate::preflight::report::{PreflightRefusal, PreflightReport};
use crate::project::ProjectError;
use crate::project::binding::Identities;

#[derive(Debug, Clone)]
pub struct Admission {
    pub fingerprint: PlanFingerprint,
    pub identities: Identities,
    pub plan_file: PathBuf,
}

impl Admission {
    pub(super) fn admit(
        &self,
        tx: &Transaction<'_>,
    ) -> Result<Option<PreflightRefusal>, ProjectError> {
        if !self.fingerprint.matches_file(&self.plan_file) {
            return Ok(Some(PreflightRefusal::PlanReplaced));
        }
        let refusal = PreflightReport::refusal(tx, self.fingerprint, &self.identities)?;
        if refusal.is_none() {
            self.identities.bind(tx)?;
        }
        Ok(refusal)
    }
}
