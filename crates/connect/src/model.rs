/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write as _};
use std::num::NonZeroU16;

use smallvec::SmallVec;
use vandelay_engine::import::{Import, Keyed, SieveScriptRow};
use vandelay_engine::jmap::wire::identity::Identity;
use vandelay_engine::jmap::wire::vacation_response::VacationResponse;
use vandelay_engine::logging::Logger;
use vandelay_engine::net::budget::{Budget, BudgetKey, BudgetLimits, Budgets};
use vandelay_engine::net::http::{ClientOptions, TlsPolicy};
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::net::token::Secret;
use vandelay_engine::net::token::registry::Tokens;
use vandelay_engine::rules::{MailRuleRow, RawRules, RuleLoss};
use vandelay_engine::sync::NotCopied;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use vandelay_stalwart::secret::HashScheme;
use vandelay_stalwart::wire::account::{Booking, ResourceKind};
use vandelay_stalwart::wire::dkim::{DkimAlgorithm, PrivateKeyPem};
use zeroize::Zeroizing;

use crate::error::ConnectError;
use crate::host::HostAccess;
use crate::plan::{SecretRef, SecretSlot};

pub struct Cx<'a> {
    pub budgets: &'a Budgets,
    pub tokens: &'a Tokens,
    pub cancel: &'a Cancel,
    pub logger: &'a Logger,
    pub secrets: &'a dyn Fn(SecretSlot<'_>, &SecretRef) -> Result<Secret, ConnectError>,
    pub refused: &'a dyn Fn(SecretSlot<'_>),
    pub host: Option<&'a HostAccess>,
    pub tls: TlsPolicy,
    pub groupware: Groupware,
}

impl Cx<'_> {
    pub fn ignore_refusal(_: SecretSlot<'_>) {}

    pub fn client_options(&self, retry: RetryPolicy) -> ClientOptions {
        ClientOptions {
            retry,
            tls: self.tls.clone(),
            logger: self.logger.clone(),
            budget: Budget::default(),
            cancel: self.cancel.clone(),
        }
    }

    pub fn secret(&self, slot: SecretSlot<'_>, secret: &SecretRef) -> Result<Secret, ConnectError> {
        (self.secrets)(slot, secret)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Groupware {
    Read,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    Yes(Method),
    No(Reason),
    Untested,
}

impl Access {
    pub fn failed(reason: impl fmt::Display) -> Access {
        Access::No(Reason::Failed(reason.to_string().into()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Imap,
    ImapMaster,
    ManageSieve,
    ManageSieveMaster,
    Csv,
    PasswdFile,
    OpenDkim,
    Graph,
    Ews,
    Ldap,
    GoogleDirectory,
    DmsConfig,
    Rspamd,
    RestApi,
    IredmailSql,
    ModoboaSql,
    HostFiles,
    MailuExport,
    ZimbraAdmin,
    #[cfg(feature = "synthetic")]
    Synthetic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    NotProvided,
    NotConfigured,
    NeedsHostAccess,
    NeedsMasterUser,
    MissingPermission(&'static str),
    Failed(Box<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surfaces {
    pub mail: Access,
    pub sieve: Access,
    pub calendars: Access,
    pub contacts: Access,
    pub files: Access,
    pub settings: Access,
    pub hashes: Access,
    pub dkim: Access,
    pub discovery: Access,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Carrier {
    Sieve,
    Api,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsCarrier {
    Sieve,
    Separate,
    Mixed {
        vacation: Carrier,
        forwarding: Carrier,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    Unlimited,
    DailyBytes(u64),
}

#[derive(Debug, Clone)]
pub struct Capabilities {
    pub surfaces: Surfaces,
    pub settings_carrier: SettingsCarrier,
    pub pacing: Pacing,
    pub host_connections: Option<NonZeroU16>,
}

#[derive(Debug, Clone, Default)]
pub struct Inventory {
    pub domains: Vec<Domain>,
    pub principals: Vec<Principal>,
    pub memberships: Vec<Membership>,
    pub losses: Vec<Loss>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Domain {
    pub name: DomainName,
    pub aliases: SmallVec<[DomainName; 1]>,
    pub dkim_selectors: SmallVec<[Box<str>; 1]>,
    pub catch_all: Option<EmailAddress>,
}

impl Domain {
    pub fn new(name: DomainName) -> Domain {
        Domain {
            name,
            aliases: SmallVec::new(),
            dkim_selectors: SmallVec::new(),
            catch_all: None,
        }
    }

    pub(crate) fn from_names(mut names: Vec<&DomainName>) -> Vec<Domain> {
        names.sort_unstable();
        names.dedup();
        names
            .into_iter()
            .map(|name| Domain::new(name.clone()))
            .collect()
    }

    pub(crate) fn record_selectors(&mut self, selectors: &[Box<str>]) {
        for selector in selectors {
            if !self.dkim_selectors.contains(selector) {
                self.dkim_selectors.push(selector.clone());
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    pub group: EmailAddress,
    pub member: EmailAddress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub kind: PrincipalKind,
    pub address: EmailAddress,
    pub target: Option<EmailAddress>,
    pub display: Option<Box<str>>,
    pub aliases: SmallVec<[EmailAddress; 2]>,
    pub login_forms: SmallVec<[Box<str>; 2]>,
    pub size: Option<u64>,
    pub items: Option<u64>,
    pub quota: Option<u64>,
    pub disabled: bool,
    pub password: PasswordSource,
}

impl Principal {
    pub fn new(kind: PrincipalKind, address: EmailAddress) -> Principal {
        Principal {
            kind,
            address,
            target: None,
            display: None,
            aliases: SmallVec::new(),
            login_forms: SmallVec::new(),
            size: None,
            items: None,
            quota: None,
            disabled: false,
            password: PasswordSource::None,
        }
    }

    pub(crate) fn disabled_since_discovery(&self) -> bool {
        self.is_enabled_user()
    }

    fn is_enabled_user(&self) -> bool {
        matches!(self.kind, PrincipalKind::User) && !self.disabled
    }

    pub fn add_alias(&mut self, alias: EmailAddress) {
        if !self.aliases.contains(&alias) {
            self.aliases.push(alias);
        }
    }

    pub fn position(principals: &[Principal], address: &EmailAddress) -> Option<usize> {
        principals
            .binary_search_by(|principal| principal.address.cmp(address))
            .ok()
    }

    pub fn find<'p>(principals: &'p [Principal], address: &EmailAddress) -> Option<&'p Principal> {
        Principal::position(principals, address).and_then(|index| principals.get(index))
    }
}

pub(crate) struct Addresses {
    pub(crate) primary: EmailAddress,
    pub(crate) aliases: SmallVec<[EmailAddress; 2]>,
}

impl Addresses {
    pub(crate) fn add(&mut self, alias: EmailAddress) {
        if alias != self.primary && !self.aliases.contains(&alias) {
            self.aliases.push(alias);
        }
    }

    pub(crate) fn principal(self, kind: PrincipalKind, display: Option<Box<str>>) -> Principal {
        Principal {
            display,
            aliases: self.aliases,
            ..Principal::new(kind, self.primary)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrincipalKind {
    User,
    Shared,
    Resource {
        kind: ResourceKind,
        capacity: Option<u32>,
        booking: Option<Booking>,
    },
    Group {
        has_mailbox: bool,
    },
    List {
        recipients: Vec<EmailAddress>,
    },
    Contact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordSource {
    None,
    Hash { scheme: Option<HashScheme> },
    Delegated,
}

pub struct Configured {
    pub import: Import,
    pub budgets: SmallVec<[(BudgetKey, BudgetLimits); 2]>,
}

#[derive(Default)]
pub struct AccountAccess {
    pub imports: SmallVec<[Configured; 4]>,
    pub losses: Vec<Loss>,
}

const FORWARDING_TAIL: usize = 96;

#[derive(Clone, PartialEq, Eq)]
pub struct RawHash(Zeroizing<Box<[u8]>>);

impl RawHash {
    pub fn new(bytes: &[u8]) -> RawHash {
        RawHash(Zeroizing::new(bytes.into()))
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for RawHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RawHash(redacted)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    None,
    Hash(RawHash),
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub rows: Option<SettingsRows>,
    pub losses: Vec<Loss>,
}

#[derive(Debug, Clone)]
pub struct SettingsRows {
    pub url: Box<str>,
    pub identities: Option<Vec<Keyed<Identity>>>,
    pub vacation: Option<VacationResponse>,
    pub rules: Option<RawRules>,
    pub forwarding: Option<Vec<Keyed<MailRuleRow>>>,
    pub sieve: Option<Vec<Keyed<SieveScriptRow>>>,
}

macro_rules! loss_kinds {
    ($($variant:ident => $name:literal,)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum LossKind {
            $($variant,)+
        }

        impl LossKind {
            pub const ALL: &[LossKind] = &[$(LossKind::$variant,)+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(LossKind::$variant => $name,)+
                }
            }

            pub fn from_name(name: &str) -> Option<LossKind> {
                hashify::map!(name.as_bytes(), LossKind, $($name => LossKind::$variant,)+).copied()
            }
        }
    };
}

loss_kinds! {
    Rule => "rule",
    Setting => "setting",
    Item => "item",
    Directory => "directory",
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loss {
    pub kind: LossKind,
    pub detail: Box<str>,
}

impl Loss {
    pub fn new(kind: LossKind, detail: fmt::Arguments<'_>) -> Loss {
        Loss {
            kind,
            detail: fmt::format(detail).into_boxed_str(),
        }
    }

    pub fn directory(detail: fmt::Arguments<'_>) -> Loss {
        Loss::new(LossKind::Directory, detail)
    }

    pub fn item(detail: fmt::Arguments<'_>) -> Loss {
        Loss::new(LossKind::Item, detail)
    }

    pub fn not_copied(note: NotCopied) -> Loss {
        Loss {
            kind: LossKind::Item,
            detail: note.detail,
        }
    }

    pub fn rule(detail: fmt::Arguments<'_>) -> Loss {
        Loss::new(LossKind::Rule, detail)
    }

    pub fn setting(detail: fmt::Arguments<'_>) -> Loss {
        Loss::new(LossKind::Setting, detail)
    }

    pub(crate) fn forwarding(
        kind: LossKind,
        prefix: &str,
        targets: &[&str],
        lost: &RuleLoss,
    ) -> Loss {
        let targets_len: usize = targets.iter().map(|target| target.len() + 1).sum();
        let mut detail = String::with_capacity(prefix.len() + targets_len + FORWARDING_TAIL);
        detail.push_str(prefix);
        for target in targets {
            let _ = write!(detail, " {target}");
        }
        let _ = write!(detail, ": {}, {}", lost.effect, lost.reason);
        Loss {
            kind,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DkimKey {
    pub selector: Box<str>,
    pub algorithm: DkimAlgorithm,
    pub private_key: PrivateKeyPem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginForm {
    Own,
    MasterSeparator(char),
    MasterAuthzid,
    Token,
    Passwordless,
    Impersonation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleAccount {
    Listed(Box<Principal>),
    Empty,
    NotListed,
    NotEnabledUser(EmailAddress),
    Unnamed,
    Unsampled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sample<'a> {
    AnyUser,
    OnlyUser,
    Named(&'a EmailAddress),
}

impl Sample<'_> {
    pub fn pick(self, principals: Vec<Principal>) -> SampleAccount {
        let mut principals = principals.into_iter();
        let found = match self {
            Sample::AnyUser => principals.find(Principal::is_enabled_user),
            Sample::Named(named) => {
                match principals.find(|principal| principal.address == *named) {
                    Some(found) => Some(found),
                    None => return SampleAccount::NotListed,
                }
            }
            Sample::OnlyUser => {
                let mut users =
                    principals.filter(|principal| matches!(principal.kind, PrincipalKind::User));
                match (users.next(), users.next()) {
                    (Some(only), None) => Some(only),
                    (Some(_), Some(_)) => return SampleAccount::Unnamed,
                    (None, _) => None,
                }
            }
        };
        match found {
            Some(principal) if principal.is_enabled_user() => {
                SampleAccount::Listed(Box::new(principal))
            }
            Some(principal) => SampleAccount::NotEnabledUser(principal.address),
            None => SampleAccount::Empty,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessCheck {
    pub login: LoginForm,
    pub inbox: bool,
    pub folders: u32,
    pub sieve: Access,
    pub dav: Access,
    pub settings: Access,
}
