/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde_json::json;

use super::Exporter;
use crate::archive::state::export::DigestName;
use crate::error::Error;
use crate::jmap::request::SetRequest;
use crate::jmap::wire::vacation_response::{SINGLETON_ID, TYPE_NAME, TargetFit, VacationResponse};
use crate::sync::TypeCounts;

impl Exporter<'_> {
    pub(super) fn reconcile_vacation(&self, counts: &mut TypeCounts) -> Result<bool, Error> {
        let Some(stored) = self.store.vacation().load().map_err(Error::partial)? else {
            return Ok(false);
        };
        let mut vacation = VacationResponse::from(stored);
        let fit = vacation.target_fit();
        match &fit {
            TargetFit::Fits => {}
            TargetFit::Trimmed(oversized) => self.options.logger.warn(format_args!(
                "vacation response: {oversized} not copied; the rest of the response is"
            )),
            TargetFit::TextFromHtml(oversized, _) => self.options.logger.warn(format_args!(
                "vacation response: {oversized} not copied; a text body taken from the HTML body is"
            )),
            TargetFit::Dropped(oversized) => self.options.logger.warn(format_args!(
                "vacation response not copied: {oversized}, and no body fits; the target's vacation response is turned off"
            )),
        }
        vacation.fit_to_target(fit);
        let digest =
            *blake3::hash(&serde_json::to_vec(&vacation).map_err(Error::partial)?).as_bytes();
        let state = self.store.export_state(self.target);
        if state.digest(DigestName::Vacation).map_err(Error::partial)? == Some(digest) {
            counts.skipped += 1;
            return Ok(true);
        }
        if self.is_dry_run() {
            counts.updated += 1;
            return Ok(true);
        }
        let outcome = self.set(
            TYPE_NAME,
            SetRequest {
                update: Some(json!({ SINGLETON_ID: vacation })),
                ..Default::default()
            },
        )?;
        counts.updated += outcome.updated.len() as u64;
        for (id, err) in &outcome.not_updated {
            self.options
                .logger
                .warn(format_args!("vacation response {id} not updated: {err}"));
            counts.failed += 1;
        }
        if outcome.not_updated.is_empty() && !outcome.updated.is_empty() {
            state
                .set_digest(DigestName::Vacation, &digest)
                .map_err(Error::partial)?;
        }
        Ok(true)
    }
}
