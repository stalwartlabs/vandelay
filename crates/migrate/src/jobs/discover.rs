/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io;
use std::sync::Arc;

use time::OffsetDateTime;
use vandelay_connect::error::ConnectError;
use vandelay_connect::host::HostError;
use vandelay_connect::plan::SecretSlot;
use vandelay_connect::rest::RestError;
use vandelay_connect::{Connector, Cx};
use vandelay_engine::error::Error;
use vandelay_engine::sync::cancel::CancelLevel;
use vandelay_engine::sync::{RunOutcome, Summary};

use super::TaskOutcome;
use crate::plan::SecretRef;
use crate::preflight::report::PreflightRefusal;
use crate::project::ProjectError;
use crate::runner::JobCtx;
use crate::scheduler::record_inventory;

pub(super) fn discover(ctx: &JobCtx) -> TaskOutcome {
    TaskOutcome::new(match run(ctx) {
        Ok(()) => RunOutcome {
            summary: Summary::default(),
            error: None,
        },
        Err(error) => RunOutcome::failed(error),
    })
}

impl JobCtx {
    pub(crate) fn with_source<R>(
        &self,
        run: impl FnOnce(&Connector, &Cx<'_>) -> Result<R, ConnectError>,
    ) -> Result<R, Error> {
        self.with_cx(|connector, cx| connector.and_then(|connector| run(&connector, cx)))?
            .map_err(engine_error)
    }

    pub(crate) fn with_cx<R>(
        &self,
        run: impl FnOnce(Result<Connector, ConnectError>, &Cx<'_>) -> R,
    ) -> Result<R, Error> {
        let source = self
            .plan
            .source()
            .map_err(|issue| Error::Usage(issue.to_string()))?;
        let logger = self.logger();
        let system = source.system();
        let secrets = |slot: SecretSlot<'_>, reference: &SecretRef| {
            self.source_secret(system, slot, reference)
        };
        let refused = |slot: SecretSlot<'_>| self.refuse_source_secret(slot);
        let cx = Cx {
            budgets: &self.budgets,
            tokens: &self.tokens,
            cancel: &self.cancel,
            logger: &logger,
            secrets: &secrets,
            refused: &refused,
            host: source.host(),
            tls: source.tls_policy(),
            groupware: self.plan.data.groupware(),
        };
        let connector = Connector::from_plan(source, &cx);
        #[cfg(vandelay_tests)]
        let connector = connector.map(|connector| self.retargeted(connector));
        let connector = connector.map(|mut connector| {
            connector.share(&self.snapshots);
            connector
        });
        Ok(run(connector, &cx))
    }
}

fn run(ctx: &JobCtx) -> Result<(), Error> {
    ctx.snapshots.renew();
    let inventory = ctx.with_source(|connector, cx| connector.inventory(cx))?;
    if ctx.cancel.level() == CancelLevel::Abort {
        return Err(Error::Cancelled);
    }
    let plan = Arc::clone(&ctx.plan);
    let identities = ctx.identities.clone();
    let at = OffsetDateTime::now_utc();
    let recorded = ctx
        .state
        .write(move |tx| {
            if !identities.record_inventory(tx)? {
                return Ok(None);
            }
            record_inventory(tx, &inventory, &plan, at).map(Some)
        })?
        .ok_or_else(|| Error::Usage(PreflightRefusal::OtherSource.to_string()))?;
    ctx.logger().info(format_args!(
        "discover: {} new, {} gone, {} back",
        recorded.added, recorded.gone, recorded.back
    ));
    for id in recorded.changed {
        ctx.account_changed(id);
    }
    Ok(())
}

impl From<ProjectError> for Error {
    fn from(error: ProjectError) -> Error {
        Error::Io(io::Error::other(error))
    }
}

pub(crate) fn engine_error(error: ConnectError) -> Error {
    match error {
        ConnectError::Engine(error) => error,
        ConnectError::Host(HostError::Cancelled { .. }) => Error::Cancelled,
        ConnectError::Host(
            error @ (HostError::OutsideRoot(_)
            | HostError::LocalCommand { .. }
            | HostError::Database(_)
            | HostError::NonUtf8Path(_)),
        ) => Error::Usage(error.to_string()),
        ConnectError::Host(error) => Error::Connection(error.to_string()),
        error @ ConnectError::Io { .. } => Error::Io(io::Error::other(error)),
        ConnectError::Rest(RestError::Cancelled) => Error::Cancelled,
        ConnectError::Rest(error) if error.is_auth_failed() => Error::Account(error.to_string()),
        ConnectError::Rest(error) => Error::Connection(error.to_string()),
        error => Error::Usage(error.to_string()),
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/discover/tests.rs"]
mod tests;
