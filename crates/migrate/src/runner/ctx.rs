/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::fmt::Display;
use std::mem;
#[cfg(vandelay_tests)]
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crossbeam_channel::Sender;
use url::Url;
#[cfg(vandelay_tests)]
use vandelay_connect::Connector;
use vandelay_connect::Pinned;
use vandelay_connect::SystemId;
use vandelay_connect::error::ConnectError;
use vandelay_connect::plan::SecretSlot;
use vandelay_engine::error::Error;
#[cfg(vandelay_tests)]
use vandelay_engine::failpoint::Failpoints;
use vandelay_engine::inspect::InspectTap;
use vandelay_engine::jmap::connect::JmapAccount;
use vandelay_engine::jmap::http::JmapClient;
use vandelay_engine::logging::{EventTx, Logger, RunTag, Sink};
use vandelay_engine::net::auth::Auth;
use vandelay_engine::net::budget::{AccountMeter, Budget, BudgetKey, BudgetLimits, Budgets};
use vandelay_engine::net::http::ClientOptions;
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::net::token::Secret;
use vandelay_engine::net::token::registry::Tokens;
use vandelay_engine::sync::RunOptions;
use vandelay_engine::sync::cancel::Cancel;

use crate::flow::fields::FieldId;
use crate::jobs::{AccountId, Owner};
use crate::plan::{Plan, PlanFingerprint, PlanIssue, SecretRef, TargetAuth};
use crate::project::binding::Identities;
use crate::project::{ProjectDir, ProjectError};
use crate::secrets::password::{TempKey, TempPasswords};
use crate::state::StateHandle;
use crate::state::archives;
use crate::state::trash::{self, Sweep};

use super::command::Command;
use super::secrets::{
    AskSlot, SecretCache, SecretError, confirms_credentials, refuses_credentials,
};

#[derive(Debug)]
pub struct JobCtx {
    pub state: StateHandle,
    pub cancel: Cancel,
    pub budgets: Budgets,
    pub tokens: Tokens,
    pub events: EventTx,
    pub plan: Arc<Plan>,
    pub fingerprint: PlanFingerprint,
    pub identities: Identities,
    pub project: ProjectDir,
    pub account: Option<AccountId>,
    pub owner: Owner,
    #[cfg(vandelay_tests)]
    pub failpoints: Failpoints,
    #[cfg(vandelay_tests)]
    pub source_origin: Option<Url>,
    #[cfg(vandelay_tests)]
    pub allow_route: Option<(IpAddr, IpAddr)>,
    pub(super) meter: Option<Arc<AccountMeter>>,
    pub(super) notify: Sender<Command>,
    pub(super) secrets: SecretCache,
    pub(super) export_gate: Arc<ExportGate>,
    pub(crate) snapshots: Pinned,
}

#[derive(Debug)]
pub(super) struct ExportGate {
    server: OnceLock<u64>,
    applied: AtomicU64,
    noted: AtomicBool,
}

pub struct TargetConnect<'p> {
    pub url: &'p Url,
    pub auth: Auth,
    pub options: ClientOptions,
}

#[derive(Debug, thiserror::Error)]
pub enum TargetConnectError {
    #[error(transparent)]
    Plan(#[from] PlanIssue),
    #[error(transparent)]
    Secret(#[from] SecretError),
}

impl Default for ExportGate {
    fn default() -> ExportGate {
        ExportGate {
            server: OnceLock::new(),
            applied: AtomicU64::new(u64::MAX),
            noted: AtomicBool::new(false),
        }
    }
}

impl ExportGate {
    fn apply(&self, concurrency: u64) {
        self.applied.fetch_min(concurrency, Ordering::Relaxed);
    }

    fn applied(&self) -> Option<u64> {
        let applied = self.applied.load(Ordering::Relaxed);
        (applied != u64::MAX).then_some(applied)
    }

    pub(super) fn kept(&self, planned: u64) -> Option<u64> {
        let applied = self.applied()?;
        let wanted = self
            .server
            .get()
            .map_or(planned, |server| planned.min(*server));
        (wanted > applied).then_some(applied)
    }

    fn unknown(&self, logger: &Logger, planned: u64, error: &dyn Display) -> u64 {
        if !self.noted.swap(true, Ordering::Relaxed) {
            logger.note(format_args!(
                "the target's request limit is unknown ({error}); exports run at most {planned} requests at once"
            ));
        }
        planned
    }
}

impl JobCtx {
    #[cfg(vandelay_tests)]
    pub fn retargeted(&self, connector: Connector) -> Connector {
        match (connector, &self.source_origin) {
            (Connector::Microsoft365(mut source), Some(origin)) => {
                source.retarget(origin);
                Connector::Microsoft365(source)
            }
            (connector, _) => connector,
        }
    }

    pub fn with_cancel<T>(&mut self, cancel: Cancel, run: impl FnOnce(&JobCtx) -> T) -> T {
        let outer = mem::replace(&mut self.cancel, cancel);
        let result = run(self);
        self.cancel = outer;
        result
    }

    pub fn tag(&self) -> RunTag {
        self.events.tag()
    }

    pub fn logger(&self) -> Logger {
        Logger::new(self.plan.advanced.log_level.engine())
            .with_sink(Sink::Channel(self.events.clone()))
    }

    pub fn archive(&self, account: AccountId) -> Result<PathBuf, ProjectError> {
        archives::archive(&self.state, &self.project, account)
    }

    pub fn meter(&self) -> Option<&Arc<AccountMeter>> {
        self.meter.as_ref()
    }

    pub fn run_options(&self, archive: PathBuf, keyed: &[(BudgetKey, BudgetLimits)]) -> RunOptions {
        let mut options = self.options(archive);
        options.budget = self.budgets.budget_with(keyed, self.meter.clone());
        options
    }

    pub fn export_options(&self, archive: PathBuf) -> Result<RunOptions, PlanIssue> {
        let target = self.plan.target()?;
        let key = target.budget_key()?;
        let tls = target.tls_policy()?;
        let planned = self.plan.export_concurrency();
        self.export_gate.apply(planned);
        let concurrency = self.export_concurrency(planned);
        self.export_gate.apply(concurrency);
        let limits = BudgetLimits {
            requests: concurrency,
            connections: concurrency,
        };
        let mut options = self.options(archive);
        options.budget = self.budgets.budget_with(&[(key, limits)], None);
        options.tls = tls;
        Ok(options)
    }

    fn export_concurrency(&self, planned: u64) -> u64 {
        let gate = &self.export_gate;
        if let Some(server) = gate.server.get() {
            return planned.min(*server);
        }
        if !self.cancel.is_running() {
            return planned;
        }
        let read = match self.target_connect() {
            Ok(target) => JmapAccount::server_limits(
                &JmapClient::new(target.auth, target.options),
                target.url.as_str(),
            ),
            Err(TargetConnectError::Secret(SecretError::Cancelled { .. })) => return planned,
            Err(error) => return gate.unknown(&self.logger(), planned, &error),
        };
        match read {
            Ok((_, limits, Some(_))) => planned.min(*gate.server.get_or_init(|| {
                limits
                    .max_concurrent_requests
                    .min(limits.max_concurrent_upload)
                    .max(1)
            })),
            Ok((_, _, None)) | Err(Error::Cancelled) => planned,
            Err(error) => gate.unknown(&self.logger(), planned, &error),
        }
    }

    pub fn target_connect(&self) -> Result<TargetConnect<'_>, TargetConnectError> {
        let target = self.plan.target()?;
        let tls = target.tls_policy()?;
        let auth = match &target.auth {
            TargetAuth::Basic { user, password } => Auth::Basic {
                user: user.to_string(),
                password: self
                    .field_secret(FieldId::TargetPassword, password)?
                    .expose()
                    .to_owned(),
            },
            TargetAuth::Bearer { token } => Auth::Bearer {
                token: self
                    .field_secret(FieldId::TargetToken, token)?
                    .expose()
                    .to_owned(),
            },
        };
        Ok(TargetConnect {
            url: &target.url,
            auth,
            options: ClientOptions {
                retry: RetryPolicy::new(self.plan.advanced.max_retries),
                tls,
                logger: self.logger(),
                budget: Budget::default(),
                cancel: self.cancel.clone(),
            },
        })
    }

    fn options(&self, archive: PathBuf) -> RunOptions {
        let mut options = RunOptions::new(archive, self.logger());
        options.threads = usize::from(self.plan.advanced.threads.get());
        options.max_retries = self.plan.advanced.max_retries;
        options.cancel = self.cancel.clone();
        #[cfg(vandelay_tests)]
        options.failpoints.clone_from(&self.failpoints);
        if self.account.is_some() {
            let (sender, tap) = InspectTap::channel();
            let _ = self.notify.send(Command::InspectTap {
                run: self.tag().run,
                tap: sender,
            });
            options.inspect = Some(tap);
        }
        options
    }

    pub fn secret(&self, reference: &SecretRef, slot: AskSlot<'_>) -> Result<Secret, SecretError> {
        self.secrets
            .resolve(reference, slot, self.account, &self.cancel)
    }

    pub fn field_secret(
        &self,
        field: FieldId,
        reference: &SecretRef,
    ) -> Result<Secret, SecretError> {
        self.secret(reference, AskSlot::field(field))
    }

    pub fn source_secret(
        &self,
        system: SystemId,
        slot: SecretSlot<'_>,
        reference: &SecretRef,
    ) -> Result<Secret, ConnectError> {
        let key = slot.key();
        self.secret(reference, AskSlot::source(system, slot, &key))
            .map_err(ConnectError::from)
    }

    pub fn refuse_source_secret(&self, slot: SecretSlot<'_>) {
        let _ = self.secrets.refuse(&slot.key());
    }

    pub fn temp_passwords(&self, accounts: &[AccountId]) -> Result<TempPasswords, ProjectError> {
        let keys = accounts.iter().copied().map(TempKey::new).collect();
        self.secrets
            .vault()
            .temp_passwords(keys, self.plan.provisioning.temp_password_length)
    }

    pub fn wipe_vault(&self) -> Result<bool, ProjectError> {
        self.secrets.wipe_vault()
    }

    pub(super) fn sweep_trash(&self) {
        let Some(account) = self.account else {
            return;
        };
        let logger = self.logger();
        match trash::sweep(&self.state, self.project.root(), Sweep::Account(account)) {
            Ok(swept) => swept
                .kept
                .iter()
                .for_each(|kept| logger.warn(format_args!("{kept}"))),
            Err(error) => logger.warn(format_args!("retired archives not deleted: {error}")),
        }
    }

    pub(super) fn settle_secrets(&self, error: Option<&Error>) {
        if confirms_credentials(error) {
            let _ = self.secrets.confirm_answers();
        } else if error.is_some_and(refuses_credentials) {
            let _ = self.secrets.forget_answers();
        }
    }

    pub fn account_changed(&self, id: AccountId) {
        let _ = self.notify.send(Command::AccountChanged(id));
    }
}
