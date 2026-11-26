/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::archive::ids::google::GoogleIds;
use crate::archive::{LocalId, SourceId, Store};
use crate::error::Error;
use crate::sync::vanish::{Children, OnRowError, RowFailure, VanishedSweep};
use crate::sync::{RunOptions, TypeCounts};
use crate::types::ObjectType;

use super::api::GoogleApi;

pub const CHUNK_SIZE: usize = 100;

pub struct GoogleCoordinator<'a> {
    pub store: Store<'a>,
    pub api: &'a GoogleApi,
    pub source: SourceId,
    pub options: &'a RunOptions,
}

impl GoogleCoordinator<'_> {
    pub fn ids(&self) -> GoogleIds<'_> {
        self.store.google_ids(self.source)
    }

    pub fn sweep(
        &self,
        ty: ObjectType,
        vanished: &[(String, LocalId)],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let noun = ty.noun();
        let logger = &self.options.logger;
        let mut swept = TypeCounts::default();
        VanishedSweep::new(self.store, OnRowError::Count, Children::Restrict).run(
            ty,
            vanished,
            &mut swept,
            |store, key, _| store.google_ids(self.source).delete(ty, key),
            |key, local, failure| match failure {
                RowFailure::Sql(e) => logger.warn(format_args!(
                    "{noun} {key} (local id {local}) could not be deleted: {e}"
                )),
                RowFailure::LiveChildren => logger.warn(format_args!(
                    "{noun} {key} (local id {local}) could not be deleted (live children?)"
                )),
            },
        )?;
        counts.add(&swept);
        Ok(())
    }
}
