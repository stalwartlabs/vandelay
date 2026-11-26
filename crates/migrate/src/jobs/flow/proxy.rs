/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use rusqlite::OptionalExtension;
use vandelay_engine::error::Error;
use vandelay_engine::logging::Logger;
use vandelay_engine::net::budget::Budget;
use vandelay_engine::net::http::ClientOptions;
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::sync::cancel::Cancel;

use crate::flow::fields::FieldId;
use crate::jobs::{AccountId, CutoverMode, FailureKind};
use crate::plan::{AccountOverride, ProxyPlan};
use crate::project::ProjectError;
use crate::proxy::{ProxyAdmin, ProxyError};
use crate::runner::JobCtx;
use crate::state::StateHandle;

pub(super) const REARM_INTERVAL: Duration = Duration::from_secs(100);
const MAX_HOLD_SECS: u32 = 120;

const LOGIN_FORMS: &str = "SELECT c.mode, p.address, p.login_forms FROM accounts c \
     JOIN principals p ON p.id = c.principal WHERE c.id = ?1";

pub(super) struct Mapped {
    pub destination: Box<str>,
    pub forms: Vec<Box<str>>,
}

pub(super) struct Proxied {
    admin: ProxyAdmin,
    forms: LoginForms,
    stalwart: Box<str>,
    logger: Logger,
}

impl From<ProxyError> for Error {
    fn from(error: ProxyError) -> Error {
        let text = error.to_string();
        match error.failure_kind() {
            FailureKind::Proxy => Error::Connection(text),
            FailureKind::ProxyLockout => Error::Account(text),
            FailureKind::Cancelled => Error::Cancelled,
            _ => Error::Usage(text),
        }
    }
}

impl JobCtx {
    pub(crate) fn proxy_admin(&self, plan: &ProxyPlan) -> Result<ProxyAdmin, Error> {
        let tls = plan
            .tls_policy()
            .map_err(|issue| Error::Usage(issue.to_string()))?;
        let token = self.field_secret(FieldId::ProxyToken, &plan.token)?;
        let options = ClientOptions {
            retry: RetryPolicy::new(self.plan.advanced.max_retries),
            tls: tls.clone(),
            logger: self.logger(),
            budget: Budget::default(),
            cancel: Cancel::default(),
        };
        ProxyAdmin::new(&plan.admin_url, &token, tls, options).map_err(Error::from)
    }
}

pub(super) fn hold_seconds(left: Duration) -> u32 {
    let seconds = left
        .as_secs()
        .saturating_add(u64::from(left.subsec_nanos() > 0));
    u32::try_from(seconds).map_or(MAX_HOLD_SECS, |seconds| seconds.min(MAX_HOLD_SECS))
}

type LoginForms = Arc<[Box<str>]>;

struct Spent<'b>(&'b Cancel);

impl Drop for Spent<'_> {
    fn drop(&mut self) {
        self.0.drain();
    }
}

pub(super) fn login_forms(
    state: &StateHandle,
    overrides: &[AccountOverride],
    id: AccountId,
) -> Result<(CutoverMode, LoginForms), Error> {
    let row = state.write(move |tx| {
        tx.prepare_cached(LOGIN_FORMS)?
            .query_row([id.get()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .optional()
            .map_err(ProjectError::from)
    })?;
    let (mode, address, forms) = row.ok_or_else(|| id.not_in_state())?;
    let malformed = |what| Error::from(ProjectError::StateMalformed { what });
    let mode: CutoverMode = mode.parse().map_err(|_| malformed("accounts.mode"))?;
    let forms = AccountOverride::effective_login_forms(overrides, &address, || {
        serde_json::from_str(&forms).map_err(|_| malformed("principals.login_forms"))
    })?;
    Ok((mode, forms.into()))
}

impl Proxied {
    pub(super) fn open(
        ctx: &JobCtx,
        id: AccountId,
    ) -> Result<(CutoverMode, Option<Proxied>), Error> {
        let (mode, forms) = login_forms(&ctx.state, &ctx.plan.accounts, id)?;
        if mode != CutoverMode::Proxy {
            return Ok((mode, None));
        }
        let plan = ctx
            .plan
            .cutover_proxy()
            .map_err(|issue| Error::Usage(issue.to_string()))?
            .ok_or_else(|| Error::Usage("the plan has no [proxy] section".into()))?;
        Ok((
            mode,
            Some(Proxied::new(
                ctx.proxy_admin(plan)?,
                forms,
                plan.new_destination.clone(),
                ctx.logger(),
            )),
        ))
    }

    pub(super) fn new(
        admin: ProxyAdmin,
        forms: LoginForms,
        stalwart: Box<str>,
        logger: Logger,
    ) -> Proxied {
        Proxied {
            admin,
            forms,
            stalwart,
            logger,
        }
    }

    pub(super) fn forms(&self) -> &LoginForms {
        &self.forms
    }

    pub(super) fn hold(&self, left: Duration) -> Result<(), Error> {
        let seconds = hold_seconds(left);
        for (delayed, form) in self.forms.iter().enumerate() {
            if let Err(error) = self.admin.delay(form, seconds) {
                self.release_quietly(self.forms.iter().take(delayed));
                return Err(Error::from(error));
            }
        }
        Ok(())
    }

    pub(super) fn rearm(&self, deadline: Instant) {
        let mut failed = 0usize;
        let mut first = None;
        for form in self.forms.iter() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if let Err(error) = self.admin.delay(form, hold_seconds(left)) {
                failed += 1;
                first.get_or_insert(error);
            }
        }
        if let Some(error) = first {
            self.logger.warn(format_args!(
                "re-arming the login hold failed for {failed} of {} login forms, retried in {} s: {error}",
                self.forms.len(),
                REARM_INTERVAL.as_secs()
            ));
        }
    }

    pub(super) fn kick(&self) -> Result<u32, Error> {
        let mut kicked = 0u32;
        for form in self.forms.iter() {
            kicked = kicked.saturating_add(self.admin.kick(form)?);
        }
        Ok(kicked)
    }

    pub(super) fn map(&self) -> Result<Mapped, Error> {
        let mut mapped = Vec::with_capacity(self.forms.len());
        for form in self.forms.iter() {
            self.admin.resolve(form)?;
            self.admin.map(form, &self.stalwart)?;
            self.admin.invalidate(Some(form))?;
            mapped.push(form.clone());
        }
        Ok(Mapped {
            destination: self.stalwart.clone(),
            forms: mapped,
        })
    }

    pub(super) fn release_quietly<'f>(&self, forms: impl Iterator<Item = &'f Box<str>>) {
        for form in forms {
            if let Err(error) = self.admin.invalidate(Some(form)) {
                self.logger.warn(format_args!(
                    "the login hold of {form} was not released; it ends by itself within {MAX_HOLD_SECS} s: {error}"
                ));
            }
        }
    }

    pub(super) fn rearm_lost(&self) {
        self.logger.warn(format_args!(
            "the login hold re-arm thread stopped unexpectedly; the holds end by themselves within {MAX_HOLD_SECS} s"
        ));
    }

    pub(super) fn keep_holding(
        &self,
        issued: Instant,
        deadline: Instant,
        every: Duration,
        stop: &Receiver<()>,
        budget: &Cancel,
    ) {
        let _spent = Spent(budget);
        let mut next = issued + every;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            match stop.recv_timeout(next.min(deadline).saturating_duration_since(now)) {
                Err(RecvTimeoutError::Timeout) => {
                    let now = Instant::now();
                    if now >= next && now < deadline {
                        next = now + every;
                        self.rearm(deadline);
                    }
                }
                Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}
