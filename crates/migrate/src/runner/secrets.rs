/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cell::RefCell;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{RecvTimeoutError, Sender, bounded};
use vandelay_connect::SystemId;
use vandelay_connect::error::ConnectError;
use vandelay_connect::plan::SecretSlot;
use vandelay_engine::error::Error;
use vandelay_engine::net::token::Secret;
use vandelay_engine::sync::cancel::Cancel;
use zeroize::Zeroizing;

use crate::flow::fields::FieldId;
use crate::flow::msg::Msg;
use crate::jobs::{AccountId, FailureKind, Server};
use crate::plan::{Plan, SecretRef};
use crate::project::ProjectError;
use crate::secrets::{AnswerReads, Answered, Generation, VaultHandle};

use super::command::Command;

pub type EnvSecrets = Arc<dyn Fn(&str) -> Option<Zeroizing<String>> + Send + Sync>;

pub const FILE_LIMIT: usize = 64 * 1024;
const ASK_POLL: Duration = Duration::from_millis(100);
const TOKEN_ERROR: &str = "oauth: ";
const TOKEN_REFUSALS: [&str; 2] = ["http 400: ", "http 401: "];
const RECONNECT_REFUSED: &str =
    "control reconnect failed: authentication failed: connection failed: ";

#[derive(Debug, Clone, Copy)]
pub struct AskSlot<'a> {
    pub key: &'a str,
    pub label: Msg,
    pub scope: AskScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskScope {
    Project,
    Account,
}

impl AskSlot<'static> {
    pub fn field(field: FieldId) -> AskSlot<'static> {
        AskSlot {
            key: field.key(),
            label: field.spec().label,
            scope: AskScope::Project,
        }
    }
}

impl<'a> AskSlot<'a> {
    pub fn source(system: SystemId, slot: SecretSlot<'_>, key: &'a str) -> AskSlot<'a> {
        match slot {
            SecretSlot::MasterPassword => {
                let field = AskSlot::field(FieldId::SourceMasterPassword);
                let label = match system {
                    SystemId::ExchangeOnPrem => Msg::AskServiceAccountPassword,
                    SystemId::Zimbra => Msg::AskAdminPassword,
                    _ => Msg::AskMasterPassword,
                };
                AskSlot {
                    key,
                    label,
                    ..field
                }
            }
            SecretSlot::ClientSecret => AskSlot {
                key,
                ..AskSlot::field(FieldId::SourceClientSecret)
            },
            SecretSlot::CertificateKey => AskSlot {
                key,
                ..AskSlot::field(FieldId::SourceCertificateKey)
            },
            SecretSlot::ServiceAccountKey => AskSlot {
                key,
                ..AskSlot::field(FieldId::SourceServiceAccount)
            },
            SecretSlot::ApiKey => AskSlot {
                key,
                ..AskSlot::field(FieldId::SourceApiKey)
            },
            SecretSlot::AccountPassword(_) if system == SystemId::MailInABox => AskSlot {
                key,
                ..AskSlot::field(FieldId::SourceAdminPassword)
            },
            SecretSlot::AccountPassword(_)
                if matches!(system, SystemId::Mailcow | SystemId::IRedMail) =>
            {
                AskSlot {
                    key,
                    label: Msg::AskSogoPassword,
                    scope: AskScope::Project,
                }
            }
            SecretSlot::AccountPassword(_) => AskSlot {
                key,
                label: Msg::ColPassword,
                scope: AskScope::Account,
            },
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("secret env:{name} is not set")]
    Env { name: Box<str> },
    #[error("secret file:{}: {reason}", path.display())]
    File { path: PathBuf, reason: Box<str> },
    #[error("secret {key} was asked for, but no operator is connected to provide it")]
    Unattended { key: Box<str> },
    #[error("secret {key}: {source}")]
    Vault { key: Box<str>, source: ProjectError },
    #[error("cancelled while waiting for secret {key}")]
    Cancelled { key: Box<str> },
    #[error(
        "secret {key}: the plan changed while this job waited for or needed the secret; run it again"
    )]
    PlanChanged { key: Box<str> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Unattended,
    PlanChanged,
}

pub type AskReply = Sender<Result<Answered, Answer>>;

pub struct SecretCache {
    vault: VaultHandle,
    env: EnvSecrets,
    notify: Sender<Command>,
    plan: Arc<Plan>,
    run: u32,
    resolved: RefCell<Vec<(Slot, Zeroizing<String>)>>,
}

enum Slot {
    Ref(SecretRef),
    Ask(Box<str>, Generation, AskScope),
}

impl Slot {
    fn is(&self, reference: &SecretRef, key: &str) -> bool {
        match (self, reference) {
            (Slot::Ask(seen, ..), SecretRef::Ask) => **seen == *key,
            (Slot::Ref(seen), reference) => seen == reference,
            (Slot::Ask(..), _) => false,
        }
    }
}

impl SecretCache {
    pub(super) fn new(
        vault: VaultHandle,
        env: EnvSecrets,
        notify: Sender<Command>,
        plan: Arc<Plan>,
        run: u32,
    ) -> SecretCache {
        SecretCache {
            vault,
            env,
            notify,
            plan,
            run,
            resolved: RefCell::new(Vec::new()),
        }
    }

    pub fn resolve(
        &self,
        reference: &SecretRef,
        slot: AskSlot<'_>,
        account: Option<AccountId>,
        cancel: &Cancel,
    ) -> Result<Secret, SecretError> {
        if let Some((_, value)) = self
            .resolved
            .borrow()
            .iter()
            .find(|(seen, _)| seen.is(reference, slot.key))
        {
            return Ok(Secret::from(value.as_str()));
        }
        let (seen, value) = match reference {
            SecretRef::Env(name) => (
                Slot::Ref(reference.clone()),
                (self.env)(name).ok_or_else(|| SecretError::Env { name: name.clone() })?,
            ),
            SecretRef::File(path) => (Slot::Ref(reference.clone()), read_file(path)?),
            SecretRef::Ask => {
                let answered = self.ask(slot, account, cancel)?;
                (
                    Slot::Ask(slot.key.into(), answered.generation, slot.scope),
                    answered.value,
                )
            }
        };
        let secret = Secret::from(value.as_str());
        self.resolved.borrow_mut().push((seen, value));
        Ok(secret)
    }

    fn ask(
        &self,
        slot: AskSlot<'_>,
        account: Option<AccountId>,
        cancel: &Cancel,
    ) -> Result<Answered, SecretError> {
        let vault_error = |source| SecretError::Vault {
            key: slot.key.into(),
            source,
        };
        let cancelled = || SecretError::Cancelled {
            key: slot.key.into(),
        };
        if let Some(answered) = self
            .vault
            .answered(slot.key, Arc::clone(&self.plan))
            .map_err(vault_error)?
        {
            return Ok(answered);
        }
        cancel.poll().map_err(|_| cancelled())?;
        let (reply, answer) = bounded(1);
        self.notify
            .send(Command::AskSecret {
                key: slot.key.into(),
                label: slot.label,
                account: account.filter(|_| slot.scope == AskScope::Account),
                plan: Arc::clone(&self.plan),
                run: self.run,
                reply,
            })
            .map_err(|_| vault_error(ProjectError::RunnerClosed))?;
        loop {
            cancel.poll().map_err(|_| cancelled())?;
            match answer.recv_timeout(ASK_POLL) {
                Ok(Ok(answered)) => return Ok(answered),
                Ok(Err(Answer::Unattended)) => {
                    return Err(SecretError::Unattended {
                        key: slot.key.into(),
                    });
                }
                Ok(Err(Answer::PlanChanged)) => {
                    return Err(SecretError::PlanChanged {
                        key: slot.key.into(),
                    });
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(vault_error(ProjectError::RunnerClosed));
                }
            }
        }
    }

    pub(super) fn wipe_vault(&self) -> Result<bool, ProjectError> {
        let removed = self.vault.wipe()?;
        self.resolved.borrow_mut().clear();
        Ok(removed)
    }

    pub(super) fn vault(&self) -> &VaultHandle {
        &self.vault
    }

    pub fn forget_answers(&self) -> Result<(), ProjectError> {
        self.settle(|_| true, VaultHandle::forget)
    }

    pub fn refuse(&self, key: &str) -> Result<(), ProjectError> {
        let refused = {
            let mut resolved = self.resolved.borrow_mut();
            let Some(index) = resolved
                .iter()
                .position(|(seen, _)| matches!(seen, Slot::Ask(seen, ..) if **seen == *key))
            else {
                return Ok(());
            };
            resolved.swap_remove(index).0
        };
        match refused {
            Slot::Ask(key, generation, _) => self.vault.forget_refused(key, generation),
            Slot::Ref(_) => Ok(()),
        }
    }

    pub fn confirm_answers(&self) -> Result<(), ProjectError> {
        self.settle(|scope| scope == AskScope::Project, VaultHandle::confirm)
    }

    fn settle(
        &self,
        scoped: impl Fn(AskScope) -> bool,
        apply: fn(&VaultHandle, AnswerReads) -> Result<(), ProjectError>,
    ) -> Result<(), ProjectError> {
        let read: AnswerReads = self
            .resolved
            .borrow()
            .iter()
            .filter_map(|(seen, _)| match seen {
                Slot::Ask(key, generation, scope) if scoped(*scope) => {
                    Some((key.clone(), *generation))
                }
                Slot::Ask(..) | Slot::Ref(_) => None,
            })
            .collect();
        if read.is_empty() {
            return Ok(());
        }
        apply(&self.vault, read)
    }
}

pub fn refuses_credentials(error: &Error) -> bool {
    match error {
        Error::Account(_) => true,
        Error::Connection(text) => {
            refused_login(error)
                || refused_by_token_endpoint(text)
                || text
                    .strip_prefix(RECONNECT_REFUSED)
                    .is_some_and(|login| refused_login(&Error::Connection(login.to_owned())))
        }
        _ => false,
    }
}

fn refused_login(error: &Error) -> bool {
    Server::Source.refusing(Some(error)).is_some()
}

fn refused_by_token_endpoint(text: &str) -> bool {
    text.strip_prefix(TOKEN_ERROR).is_some_and(|answer| {
        TOKEN_REFUSALS
            .iter()
            .any(|status| answer.starts_with(status))
    })
}

pub fn confirms_credentials(error: Option<&Error>) -> bool {
    matches!(error, None | Some(Error::Partial(_)))
}

impl SecretError {
    pub fn failure_kind(&self) -> FailureKind {
        match self {
            SecretError::Cancelled { .. } => FailureKind::Cancelled,
            SecretError::Vault { .. } => FailureKind::Internal,
            SecretError::Env { .. }
            | SecretError::File { .. }
            | SecretError::Unattended { .. }
            | SecretError::PlanChanged { .. } => FailureKind::MissingSecret,
        }
    }
}

impl From<SecretError> for ConnectError {
    fn from(error: SecretError) -> ConnectError {
        match error {
            SecretError::Cancelled { .. } => ConnectError::Engine(Error::Cancelled),
            SecretError::Env { .. }
            | SecretError::File { .. }
            | SecretError::Unattended { .. }
            | SecretError::PlanChanged { .. }
            | SecretError::Vault { .. } => ConnectError::Secret(error.to_string().into()),
        }
    }
}

impl fmt::Debug for SecretCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretCache")
            .field("resolved", &self.resolved.borrow().len())
            .finish_non_exhaustive()
    }
}

fn read_file(path: &Path) -> Result<Zeroizing<String>, SecretError> {
    let failed = |reason: &dyn fmt::Display| SecretError::File {
        path: path.to_path_buf(),
        reason: reason.to_string().into(),
    };
    if !fs::metadata(path)
        .map_err(|error| failed(&error))?
        .is_file()
    {
        return Err(failed(&"not a regular file"));
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(FILE_LIMIT + 1));
    File::open(path)
        .and_then(|file| file.take(FILE_LIMIT as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error: io::Error| failed(&error))?;
    if bytes.len() > FILE_LIMIT {
        return Err(failed(&"larger than 64 KiB"));
    }
    let text = match bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
    {
        Some(text) => text,
        None => &bytes,
    };
    str::from_utf8(text)
        .map(|text| Zeroizing::new(text.to_owned()))
        .map_err(|_| failed(&"not UTF-8"))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/runner/secrets/tests.rs"]
mod tests;
