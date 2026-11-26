/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod directory;
mod groupware;
pub mod knobs;
pub mod mail;
pub mod rng;
pub mod spool;

use std::collections::HashSet;
use std::fmt::Write as _;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::imap::automap::Automap;
use vandelay_engine::import::dav::LocalDavImport;
use vandelay_engine::import::imap::DeletedMessages;
use vandelay_engine::import::maildir::MaildirImport;
use vandelay_engine::import::{Keyed, SieveScriptRow};
use vandelay_engine::jmap::wire::vacation_response::VacationResponse;
use vandelay_engine::logging::Logger;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::rules::RawRules;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

use crate::error::ConnectError;
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Configured, Credential, Cx, DkimKey,
    Inventory, LoginForm, Method, Pacing, Principal, Reason, Settings, SettingsCarrier,
    SettingsRows, Surfaces,
};
use crate::plan::{HostAccessPlan, PlanSecrets, resolve};
use directory::{Account, Directory, dkim_key};
use knobs::{Folders, Percent, Skew};
use mail::{MAX_MESSAGE, MAX_MESSAGES, MIN_MESSAGE, Mail};
use rng::{Rng, Stream};
use spool::{Buffers, DAV, Generated, MAILDIR, Outcome, Spool};

const GENERATOR: &str = "synthetic-1";
const SIEVE_NAME: &str = "synthetic";
const SIEVE_SCRIPT: &[u8] = b"require [\"fileinto\"];\nif header :contains \"subject\" \"invoice\" {\n    fileinto \"Archive\";\n}\n";
const VACATION_SUBJECT: &str = "Out of office";
const VACATION_TEXT: &str = "I am away this week and will answer when I am back.";
const MAX_ACCOUNTS: u32 = 100_000;
const MAX_SLOW_MS: u32 = 60_000;
const REFUSED: &str = "synthetic fault: the source refused the login of";
const FLAKY: &str = "synthetic fault: transient failure reading";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub seed: u64,
    #[serde(default)]
    pub epoch: u32,
    pub spool: PathBuf,
    pub accounts: u32,
    pub domains: NonZeroU16,
    #[serde(default)]
    pub lists: u32,
    #[serde(default)]
    pub shared: u32,
    pub folders: Folders,
    pub messages: Skew<0, MAX_MESSAGES>,
    pub size: Skew<MIN_MESSAGE, MAX_MESSAGE>,
    #[serde(default = "zero")]
    pub attachments: Percent,
    #[serde(default = "zero")]
    pub unicode: Percent,
    #[serde(default = "zero")]
    pub sieve: Percent,
    #[serde(default = "zero")]
    pub vacation: Percent,
    #[serde(default = "zero")]
    pub groupware: Percent,
    #[serde(default)]
    pub signed_domains: u16,
    #[serde(default, skip_serializing_if = "Faults::is_none")]
    pub faults: Faults,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Faults {
    #[serde(default)]
    pub slow: u32,
    #[serde(default)]
    pub slow_ms: u32,
    #[serde(default)]
    pub flaky: u32,
    #[serde(default)]
    pub refused: u32,
}

const fn zero() -> Percent {
    Percent::ZERO
}

impl Faults {
    fn is_none(&self) -> bool {
        *self == Faults::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    Slow(Duration),
    Flaky,
    Refused,
}

impl Fault {
    const fn name(self) -> Option<&'static str> {
        match self {
            Fault::None => None,
            Fault::Slow(_) => Some("slow"),
            Fault::Flaky => Some("flaky"),
            Fault::Refused => Some("refused"),
        }
    }
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        SmallVec::new()
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        TlsPolicy::Verify
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        None
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        resolve(project_root, &mut self.spool);
    }

    fn total_accounts(&self) -> usize {
        usize::try_from(self.accounts.saturating_add(self.shared)).unwrap_or(usize::MAX)
    }

    fn check(&self) -> Result<(), ConnectError> {
        let invalid = |what: &str, error: &str| ConnectError::Synthetic {
            what: what.into(),
            error: error.into(),
        };
        if self.accounts == 0
            || self
                .accounts
                .saturating_add(self.shared)
                .saturating_add(self.lists)
                > MAX_ACCOUNTS
        {
            return Err(invalid(
                "accounts",
                "between 1 and 100000 with shared and lists",
            ));
        }
        if self.signed_domains > self.domains.get() {
            return Err(invalid("signed_domains", "at most the number of domains"));
        }
        let Faults {
            slow,
            slow_ms,
            flaky,
            refused,
        } = self.faults;
        if slow_ms > MAX_SLOW_MS {
            return Err(invalid("faults.slow_ms", "at most 60000"));
        }
        if u64::from(slow) + u64::from(flaky) + u64::from(refused) > u64::from(self.accounts) {
            return Err(invalid(
                "faults",
                "slow, flaky and refused exceed the accounts",
            ));
        }
        Ok(())
    }

    fn fingerprint(&self) -> String {
        let mut content = self.clone();
        content.faults = Faults::default();
        content.spool = PathBuf::new();
        let mut hasher = blake3::Hasher::new();
        hasher.update(GENERATOR.as_bytes());
        if let Ok(json) = serde_json::to_vec(&content) {
            hasher.update(&json);
        }
        hasher.finalize().to_hex().to_string()
    }

    fn faults_by_ordinal(&self) -> Vec<(u64, Fault)> {
        let Faults {
            slow,
            slow_ms,
            flaky,
            refused,
        } = self.faults;
        let users = u64::from(self.accounts);
        let mut rng = Rng::new(self.seed, Stream::Faults, &[]);
        let total = usize::try_from(u64::from(slow) + u64::from(flaky) + u64::from(refused))
            .unwrap_or_default();
        let mut chosen: Vec<(u64, Fault)> = Vec::with_capacity(total);
        let mut taken = HashSet::with_capacity(total);
        let delay = Duration::from_millis(slow_ms.into());
        for (count, fault) in [
            (refused, Fault::Refused),
            (flaky, Fault::Flaky),
            (slow, Fault::Slow(delay)),
        ] {
            let mut left = count;
            while left > 0 {
                let ordinal = rng.below(users);
                if taken.insert(ordinal) {
                    chosen.push((ordinal, fault));
                    left -= 1;
                }
            }
        }
        chosen.sort_unstable_by_key(|(ordinal, _)| *ordinal);
        chosen
    }
}

pub struct Source {
    plan: Plan,
    directory: Directory,
    faults: Vec<(u64, Fault)>,
    fingerprint: String,
}

impl Source {
    pub fn from_plan(plan: &Plan, _cx: &Cx<'_>) -> Result<Source, ConnectError> {
        plan.check()?;
        let directory = Directory::build(plan)?;
        Ok(Source {
            faults: plan.faults_by_ordinal(),
            fingerprint: plan.fingerprint(),
            plan: plan.clone(),
            directory,
        })
    }

    fn spool(&self) -> Spool<'_> {
        Spool {
            root: &self.plan.spool,
            fingerprint: &self.fingerprint,
        }
    }

    pub fn faulted(&self) -> impl Iterator<Item = (&EmailAddress, &'static str)> {
        self.directory.accounts.iter().filter_map(|account| {
            self.fault(account)
                .name()
                .map(|name| (&account.address, name))
        })
    }

    fn fault(&self, account: &Account) -> Fault {
        self.faults
            .binary_search_by_key(&account.ordinal, |(ordinal, _)| *ordinal)
            .ok()
            .and_then(|index| self.faults.get(index))
            .map_or(Fault::None, |(_, fault)| *fault)
    }

    fn inject(&self, account: &Account, cx: &Cx<'_>) -> Result<(), ConnectError> {
        match self.fault(account) {
            Fault::None => Ok(()),
            Fault::Slow(delay) => cx.cancel.sleep(delay).map_err(|_| Error::Cancelled.into()),
            Fault::Flaky if self.spool().first_failure(account, self.plan.epoch)? => {
                Err(account.fault_error(FLAKY, Error::Connection))
            }
            Fault::Flaky => Ok(()),
            Fault::Refused => Err(account.fault_error(REFUSED, Error::Account)),
        }
    }

    fn slow(&self, account: &Account, cancel: &Cancel) -> Result<(), ConnectError> {
        match self.fault(account) {
            Fault::Slow(delay) => cancel.sleep(delay).map_err(|_| Error::Cancelled.into()),
            _ => Ok(()),
        }
    }

    fn generate_all(&self, cx: &Cx<'_>) -> Result<(Tally, Vec<Generated>), ConnectError> {
        let spool = self.spool();
        spool::create_dir(spool.root)?;
        let accounts = &self.directory.accounts;
        let next = AtomicUsize::new(0);
        let found = Mutex::new((Tally::default(), vec![Generated::default(); accounts.len()]));
        let workers = thread::available_parallelism().map_or(1, |count| count.get());
        thread::scope(|scope| {
            let handles: Vec<_> = (0..workers.min(accounts.len()))
                .map(|_| {
                    scope.spawn(|| -> Result<(), ConnectError> {
                        let mut buffers = Buffers::default();
                        let mut tally = Tally::default();
                        let mut done = Vec::new();
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(account) = accounts.get(index) else {
                                break;
                            };
                            cx.cancel.check()?;
                            let outcome = spool.ensure(&self.plan, account, &mut buffers)?;
                            tally.add(outcome);
                            done.push((index, outcome.generated()));
                        }
                        if let Ok(mut found) = found.lock() {
                            found.0.merge(tally);
                            for (index, generated) in done {
                                if let Some(slot) = found.1.get_mut(index) {
                                    *slot = generated;
                                }
                            }
                        }
                        Ok(())
                    })
                })
                .collect();
            handles.into_iter().try_for_each(|handle| {
                handle.join().unwrap_or_else(|_| {
                    Err(ConnectError::Synthetic {
                        what: "spool".into(),
                        error: "a generator thread panicked".into(),
                    })
                })
            })
        })?;
        Ok(found.into_inner().unwrap_or_default())
    }

    pub fn probe(&self, _cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let yes = || Access::Yes(Method::Synthetic);
        let groupware = match self.plan.groupware.get() {
            0 => Access::No(Reason::NotConfigured),
            _ => yes(),
        };
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: yes(),
                sieve: yes(),
                calendars: groupware.clone(),
                contacts: groupware,
                files: Access::No(Reason::NotProvided),
                settings: yes(),
                hashes: yes(),
                dkim: match self.plan.signed_domains {
                    0 => Access::No(Reason::NotConfigured),
                    _ => yes(),
                },
                discovery: yes(),
            },
            settings_carrier: SettingsCarrier::Separate,
            pacing: Pacing::Unlimited,
            host_connections: None,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let (tally, generated) = self.generate_all(cx)?;
        tally.report(cx.logger, &self.plan.spool);
        for (address, fault) in self.faulted() {
            cx.logger
                .progress(format_args!("Synthetic fault on {address}: {fault}"));
        }
        let mut inventory = self.directory.inventory.clone();
        for principal in &mut inventory.principals {
            let Some(counts) = self
                .directory
                .position(&principal.address)
                .and_then(|index| generated.get(index))
            else {
                continue;
            };
            principal.items = Some(counts.messages + counts.groupware);
            principal.size = Some(counts.bytes);
        }
        Ok(inventory)
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let account = self.directory.account(&account.address)?;
        self.inject(account, cx)?;
        let spool = self.spool();
        let outcome = spool.ensure(&self.plan, account, &mut Buffers::default())?;
        if let Outcome::Written(generated) = outcome {
            cx.logger.progress(format_args!(
                "Synthetic spool for {}: {} messages, {} bytes",
                account.address, generated.messages, generated.bytes
            ));
        }
        let dir = spool.account_dir(account);
        let mut imports = SmallVec::new();
        imports.push(Configured {
            import: MaildirImport {
                maildir: dir.join(MAILDIR),
                include: Vec::new(),
                exclude: Vec::new(),
                folder: Vec::new(),
                automap: Automap::Enabled,
                deleted: DeletedMessages::Skip,
                source_change: SourceChange::Reject,
            }
            .into(),
            budgets: SmallVec::new(),
        });
        if outcome.generated().groupware > 0 {
            imports.push(Configured {
                import: LocalDavImport {
                    root: dir.join(DAV),
                    source_change: SourceChange::Reject,
                }
                .into(),
                budgets: SmallVec::new(),
            });
        }
        Ok(AccountAccess {
            imports,
            losses: Vec::new(),
        })
    }

    pub fn check_access(
        &self,
        account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let account = self.directory.account(&account.address)?;
        let folders = Mail::new(&self.plan, account).folders.len();
        Ok(AccessCheck {
            login: LoginForm::Passwordless,
            inbox: true,
            folders: u32::try_from(folders).unwrap_or(u32::MAX),
            sieve: Access::Yes(Method::Synthetic),
            dav: match account.has_groupware(&self.plan) {
                true => Access::Yes(Method::Synthetic),
                false => Access::No(Reason::NotProvided),
            },
            settings: Access::Yes(Method::Synthetic),
        })
    }

    pub fn credential(
        &self,
        account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<Credential, ConnectError> {
        let account = self.directory.account(&account.address)?;
        Ok(match account.hash(self.plan.seed)? {
            Some(hash) => Credential::Hash(hash),
            None => Credential::None,
        })
    }

    pub fn settings(&self, account: &Principal, cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        let account = self.directory.account(&account.address)?;
        self.slow(account, cx.cancel)?;
        let mut rng = Rng::new(self.plan.seed, Stream::Settings, &[account.ordinal]);
        let sieve = rng.chance(self.plan.sieve);
        let vacation = rng.chance(self.plan.vacation);
        let mut origin = String::with_capacity(account.address.as_str().len() + 16);
        let _ = write!(origin, "{}/{SIEVE_NAME}", account.address);
        let mut url = String::with_capacity(32);
        let _ = write!(url, "synthetic:{}", self.plan.seed);
        Ok(Settings {
            rows: Some(SettingsRows {
                url: url.into_boxed_str(),
                identities: None,
                vacation: Some(VacationResponse {
                    is_enabled: vacation,
                    subject: vacation.then(|| VACATION_SUBJECT.into()),
                    text_body: vacation.then(|| VACATION_TEXT.into()),
                    ..VacationResponse::default()
                }),
                rules: Some(RawRules::Empty),
                forwarding: Some(Vec::new()),
                sieve: Some(match sieve {
                    true => vec![Keyed {
                        origin: origin.into_boxed_str(),
                        row: SieveScriptRow {
                            name: SIEVE_NAME.into(),
                            is_active: true,
                            content: SIEVE_SCRIPT.to_vec(),
                        },
                    }],
                    false => Vec::new(),
                }),
            }),
            losses: Vec::new(),
        })
    }

    pub fn dkim(&self, domain: &DomainName, _cx: &Cx<'_>) -> Result<Option<DkimKey>, ConnectError> {
        self.directory
            .signed(domain)
            .map(|index| dkim_key(self.plan.seed, index, domain))
            .transpose()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub written: u64,
    pub reused: u64,
    pub total: Generated,
}

impl Tally {
    fn add(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Written(_) => self.written += 1,
            Outcome::Reused(_) => self.reused += 1,
        }
        let generated = outcome.generated();
        self.total.bytes += generated.bytes;
        self.total.messages += generated.messages;
        self.total.groupware += generated.groupware;
    }

    fn merge(&mut self, other: Tally) {
        self.written += other.written;
        self.reused += other.reused;
        self.total.bytes += other.total.bytes;
        self.total.messages += other.total.messages;
        self.total.groupware += other.total.groupware;
    }

    fn report(&self, logger: &Logger, root: &Path) {
        logger.progress(format_args!(
            "Synthetic spool {}: {} accounts ({} written, {} reused), {} messages, {} calendar and contact items, {} bytes measured",
            root.display(),
            self.written + self.reused,
            self.written,
            self.reused,
            self.total.messages,
            self.total.groupware,
            self.total.bytes
        ));
    }
}

impl Account {
    fn fault_error(&self, text: &str, kind: impl FnOnce(String) -> Error) -> ConnectError {
        let mut detail = String::with_capacity(text.len() + self.address.as_str().len() + 1);
        let _ = write!(detail, "{text} {}", self.address);
        ConnectError::Engine(kind(detail))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/synthetic/tests.rs"]
mod tests;
