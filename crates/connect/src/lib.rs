/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod csv;
pub mod detect;
pub mod dms;
pub mod dovecot;
pub mod error;
pub mod exchange;
pub mod google;
pub mod host;
pub mod identity;
pub mod imap;
pub mod iredmail;
pub mod mail;
pub mod mailcow;
pub mod mailinabox;
pub mod mailu;
pub mod microsoft;
pub mod model;
pub mod modoboa;
pub mod plan;
mod reply;
pub mod rest;
pub mod snapshots;
pub mod sogo;
#[cfg(feature = "synthetic")]
pub mod synthetic;
#[cfg(vandelay_tests)]
pub mod test_origin;
pub mod zimbra;

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use vandelay_engine::net::http::TlsPolicy;
use vandelay_stalwart::provision::desired::DomainName;

pub use error::ConnectError;
use imap::Accounts;
pub use model::{
    AccessCheck, AccountAccess, Capabilities, Credential, Cx, DkimKey, Inventory, Principal,
    Settings,
};
use model::{Sample, SampleAccount};
pub use plan::HostAccessPlan;
use plan::{SecretRef, SecretSlot};
pub use snapshots::{Pinned, Snapshots};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    One,
    Two,
    Base,
}

macro_rules! dispatch {
    (
        $variants:tt;
        nullary { $($nullary:ident -> $nullary_out:ty;)+ }
        unary { $($unary:ident($arg:ident: $ty:ty) -> $unary_out:ty;)+ }
    ) => {
        $(dispatch!(@nullary $variants $nullary -> $nullary_out);)+
        $(dispatch!(@unary $variants $unary($arg: $ty) -> $unary_out);)+
    };
    (@nullary [$($(#[$meta:meta])* $variant:ident)+] $method:ident -> $out:ty) => {
        pub fn $method(&self, cx: &Cx<'_>) -> Result<$out, ConnectError> {
            match self {
                $($(#[$meta])* Connector::$variant(source) => source.$method(cx),)+
            }
        }
    };
    (@unary [$($(#[$meta:meta])* $variant:ident)+] $method:ident($arg:ident: $ty:ty) -> $out:ty) => {
        pub fn $method(&self, $arg: $ty, cx: &Cx<'_>) -> Result<$out, ConnectError> {
            match self {
                $($(#[$meta])* Connector::$variant(source) => source.$method($arg, cx),)+
            }
        }
    };
}

macro_rules! connectors {
    (
        built { $($variant:ident => $module:ident, $name:tt, $tier:expr;)+ }
        gated { $($(#[$gmeta:meta])* $gated:ident => $gmodule:ident, $gname:tt, $gtier:expr;)* }
        planned { $($planned:ident => $planned_name:tt, $planned_tier:expr;)+ }
    ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum SystemId {
            $(#[serde(rename = $name)] $variant,)+
            $($(#[$gmeta])* #[serde(rename = $gname)] $gated,)*
            $(#[serde(rename = $planned_name)] $planned,)+
        }

        impl SystemId {
            pub const ALL: &'static [SystemId] = &[
                $(SystemId::$variant,)+
                $($(#[$gmeta])* SystemId::$gated,)*
                $(SystemId::$planned,)+
            ];

            pub const fn name(self) -> &'static str {
                match self {
                    $(SystemId::$variant => $name,)+
                    $($(#[$gmeta])* SystemId::$gated => $gname,)*
                    $(SystemId::$planned => $planned_name,)+
                }
            }

            pub const fn tier(self) -> Tier {
                match self {
                    $(SystemId::$variant => $tier,)+
                    $($(#[$gmeta])* SystemId::$gated => $gtier,)*
                    $(SystemId::$planned => $planned_tier,)+
                }
            }

            pub const fn has_connector(self) -> bool {
                match self {
                    $(SystemId::$variant => true,)+
                    $($(#[$gmeta])* SystemId::$gated => true,)*
                    $(SystemId::$planned => false,)+
                }
            }

            pub fn from_name(name: &str) -> Option<SystemId> {
                hashify::map!(
                    name.as_bytes(),
                    SystemId,
                    $($name => SystemId::$variant,)+
                    $($planned_name => SystemId::$planned,)+
                )
                .copied()
                .or_else(|| SystemId::gated(name))
            }

            fn gated(name: &str) -> Option<SystemId> {
                $($(#[$gmeta])* if name == $gname { return Some(SystemId::$gated); })*
                let _ = name;
                None
            }
        }

        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(tag = "system")]
        pub enum SourcePlan {
            $(#[serde(rename = $name)] $variant($module::Plan),)+
            $($(#[$gmeta])* #[serde(rename = $gname)] $gated($gmodule::Plan),)*
        }

        impl SourcePlan {
            pub const fn system(&self) -> SystemId {
                match self {
                    $(SourcePlan::$variant(_) => SystemId::$variant,)+
                    $($(#[$gmeta])* SourcePlan::$gated(_) => SystemId::$gated,)*
                }
            }

            pub fn tls_policy(&self) -> TlsPolicy {
                match self {
                    $(SourcePlan::$variant(plan) => plan.tls_policy(),)+
                    $($(#[$gmeta])* SourcePlan::$gated(plan) => plan.tls_policy(),)*
                }
            }

            pub fn secrets(&self) -> impl Iterator<Item = (SecretSlot<'_>, &SecretRef)> {
                match self {
                    $(SourcePlan::$variant(plan) => plan.secrets(),)+
                    $($(#[$gmeta])* SourcePlan::$gated(plan) => plan.secrets(),)*
                }
                .into_iter()
            }

            pub fn host(&self) -> Option<&HostAccessPlan> {
                match self {
                    $(SourcePlan::$variant(plan) => plan.host(),)+
                    $($(#[$gmeta])* SourcePlan::$gated(plan) => plan.host(),)*
                }
            }

            pub fn resolve_paths(&mut self, project_root: &Path) {
                match self {
                    $(SourcePlan::$variant(plan) => plan.resolve_paths(project_root),)+
                    $($(#[$gmeta])* SourcePlan::$gated(plan) => plan.resolve_paths(project_root),)*
                }
            }
        }

        pub enum Connector {
            $($variant(Box<$module::Source>),)+
            $($(#[$gmeta])* $gated(Box<$gmodule::Source>),)*
        }

        impl Connector {
            pub fn from_plan(plan: &SourcePlan, cx: &Cx<'_>) -> Result<Connector, ConnectError> {
                match plan {
                    $(SourcePlan::$variant(plan) => $module::Source::from_plan(plan, cx).map(|source| Connector::$variant(Box::new(source))),)+
                    $($(#[$gmeta])* SourcePlan::$gated(plan) => $gmodule::Source::from_plan(plan, cx).map(|source| Connector::$gated(Box::new(source))),)*
                }
            }

            pub const fn system(&self) -> SystemId {
                match self {
                    $(Connector::$variant(_) => SystemId::$variant,)+
                    $($(#[$gmeta])* Connector::$gated(_) => SystemId::$gated,)*
                }
            }

            dispatch! {
                [$($variant)+ $($(#[$gmeta])* $gated)*];
                nullary {
                    probe -> Capabilities;
                    inventory -> Inventory;
                }
                unary {
                    access(account: &Principal) -> AccountAccess;
                    check_access(account: &Principal) -> AccessCheck;
                    credential(account: &Principal) -> Credential;
                    settings(account: &Principal) -> Settings;
                    dkim(domain: &DomainName) -> Option<DkimKey>;
                }
            }
        }
    };
}

connectors! {
    built {
        Dovecot => dovecot, "dovecot", Tier::Two;
        DockerMailserver => dms, "docker-mailserver", Tier::Two;
        IRedMail => iredmail, "iredmail", Tier::Two;
        Imap => imap, "imap", Tier::Base;
        Microsoft365 => microsoft, "m365", Tier::One;
        Google => google, "google", Tier::One;
        Mailcow => mailcow, "mailcow", Tier::Two;
        Modoboa => modoboa, "modoboa", Tier::Two;
        Mailu => mailu, "mailu", Tier::Two;
        MailInABox => mailinabox, "mail-in-a-box", Tier::Two;
        Zimbra => zimbra, "zimbra", Tier::Two;
        ExchangeOnPrem => exchange, "exchange", Tier::One;
    }
    gated {
        #[cfg(feature = "synthetic")]
        Synthetic => synthetic, "synthetic", Tier::Base;
    }
    planned {
        Stalwart => "stalwart", Tier::Base;
        Jmap => "jmap", Tier::Base;
        Local => "local", Tier::Base;
    }
}

impl Connector {
    pub fn sample_account(
        &self,
        sample: Sample<'_>,
        cx: &Cx<'_>,
    ) -> Result<SampleAccount, ConnectError> {
        match self {
            Connector::Microsoft365(_) | Connector::Google(_) => Ok(SampleAccount::Unsampled),
            #[cfg(feature = "synthetic")]
            Connector::Synthetic(_) => Ok(SampleAccount::Unsampled),
            Connector::Dovecot(_)
            | Connector::DockerMailserver(_)
            | Connector::IRedMail(_)
            | Connector::Imap(_)
            | Connector::Mailcow(_)
            | Connector::Modoboa(_)
            | Connector::Mailu(_)
            | Connector::MailInABox(_)
            | Connector::Zimbra(_)
            | Connector::ExchangeOnPrem(_) => Ok(sample.pick(self.inventory(cx)?.principals)),
        }
    }

    pub fn share(&mut self, snapshots: &Pinned) {
        if let Connector::Zimbra(source) = self {
            source.share(snapshots);
        }
    }

    #[cfg(vandelay_tests)]
    pub fn is_pinned_to(&self, snapshots: &Pinned) -> bool {
        matches!(self, Connector::Zimbra(source) if source.is_pinned_to(snapshots))
    }
}

impl SourcePlan {
    pub fn uses_user_login(&self) -> bool {
        matches!(self, SourcePlan::Imap(plan) if matches!(plan.accounts, Accounts::User(_)))
    }

    pub fn reads_mail_over_imap(&self) -> bool {
        match self {
            SourcePlan::Microsoft365(_) | SourcePlan::ExchangeOnPrem(_) => false,
            SourcePlan::Google(plan) => plan.route == google::Route::Imap,
            SourcePlan::Dovecot(_)
            | SourcePlan::DockerMailserver(_)
            | SourcePlan::IRedMail(_)
            | SourcePlan::Imap(_)
            | SourcePlan::Mailcow(_)
            | SourcePlan::Modoboa(_)
            | SourcePlan::Mailu(_)
            | SourcePlan::MailInABox(_)
            | SourcePlan::Zimbra(_) => true,
            #[cfg(feature = "synthetic")]
            SourcePlan::Synthetic(_) => false,
        }
    }
}

impl fmt::Display for SystemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for SystemId {
    type Err = ConnectError;

    fn from_str(name: &str) -> Result<SystemId, ConnectError> {
        SystemId::from_name(name).ok_or_else(|| ConnectError::UnknownSystem(name.into()))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/connect/src/tests.rs"]
mod tests;
