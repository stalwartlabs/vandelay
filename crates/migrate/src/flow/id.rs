/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::{Deserialize, Serialize};
use vandelay_connect::detect::Side;

use super::msg::Msg;

macro_rules! named_ids {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum $name {
            $(#[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub const fn name(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn from_name(name: &[u8]) -> Option<$name> {
                hashify::map!(name, $name, $($text => $name::$variant),+).copied()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.name())
            }
        }
    };
}

pub(crate) use named_ids;

named_ids! {
    StepId {
        Start => "start",
        Target => "target",
        SourceDetect => "source-detect",
        SourceAccess => "source-access",
        Accounts => "accounts",
        Account => "account",
        Data => "data",
        Provisioning => "provisioning",
        Cutover => "cutover",
        Preflight => "preflight",
        Dashboard => "dashboard",
        AccountDetail => "account-detail",
        CutoverProxy => "cutover-proxy",
        CutoverDomain => "cutover-domain",
        Verify => "verify",
    }
}

named_ids! {
    ActionId {
        Discover => "discover",
        Preflight => "preflight",
        Provision => "provision",
        Run => "run",
        RetryFailed => "retry-failed",
        Rerun => "rerun",
        Delta => "delta",
        DeltaSweep => "delta-sweep",
        Pause => "pause",
        Resume => "resume",
        Stop => "stop",
        Skip => "skip",
        Unskip => "unskip",
        Switch => "switch",
        ContinueAnyway => "continue-anyway",
        RetryStep => "retry-step",
        ConfirmMx => "confirm-mx",
        Verify => "verify",
        AcceptVerify => "accept-verify",
        Complete => "complete",
        Finish => "finish",
        Pipeline => "pipeline",
    }
}

named_ids! {
    TableId {
        Accounts => "accounts",
        Domains => "domains",
        Lists => "lists",
        Conflicts => "conflicts",
        Detections => "detections",
        Preflight => "preflight",
        Dashboard => "dashboard",
        Switch => "switch",
        DomainChecklist => "domain-checklist",
        Verify => "verify",
        Losses => "losses",
    }
}

named_ids! {
    TestId {
        Target => "target",
        Proxy => "proxy",
        Source => "source",
    }
}

named_ids! {
    GuideId {
        StalwartSource => "stalwart-source",
        DovecotMaster => "dovecot-master",
        DockerMailserver => "docker-mailserver",
        Iredmail => "iredmail",
        Mailcow => "mailcow",
        Modoboa => "modoboa",
        Mailu => "mailu",
        MailInABox => "mail-in-a-box",
        Zimbra => "zimbra",
        Exchange => "exchange",
        Imap => "imap",
        Csv => "csv",
        SplitDelivery => "split-delivery",
        Proxy => "proxy",
        MailMerge => "mail-merge",
        Microsoft365 => "m365",
        Google => "google",
    }
}

named_ids! {
    ReportFormat {
        Json => "json",
        Html => "html",
    }
}

named_ids! {
    DownloadKind {
        Plan => "plan",
        TemporaryPasswords => "temporary-passwords",
        UsersCsv => "users-csv",
        UsersJson => "users-json",
        UsersLdif => "users-ldif",
        Audit => "audit",
    }
}

impl StepId {
    pub const OPS: [StepId; 5] = [
        StepId::Preflight,
        StepId::Dashboard,
        StepId::CutoverProxy,
        StepId::CutoverDomain,
        StepId::Verify,
    ];

    pub const fn title(self) -> Msg {
        match self {
            StepId::Start => Msg::StepStart,
            StepId::Target => Msg::StepTarget,
            StepId::SourceDetect => Msg::StepSourceDetect,
            StepId::SourceAccess => Msg::StepSourceAccess,
            StepId::Accounts => Msg::StepAccounts,
            StepId::Account => Msg::StepAccount,
            StepId::Data => Msg::StepData,
            StepId::Provisioning => Msg::StepProvisioning,
            StepId::Cutover => Msg::StepCutover,
            StepId::Preflight => Msg::StepPreflight,
            StepId::Dashboard => Msg::StepDashboard,
            StepId::AccountDetail => Msg::StepAccountDetail,
            StepId::CutoverProxy => Msg::StepCutoverProxy,
            StepId::CutoverDomain => Msg::StepCutoverDomain,
            StepId::Verify => Msg::StepVerify,
        }
    }

    pub const fn test(self) -> Option<TestId> {
        match self {
            StepId::Target => Some(TestId::Target),
            StepId::SourceAccess => Some(TestId::Source),
            StepId::Cutover => Some(TestId::Proxy),
            _ => None,
        }
    }

    pub const fn detect_side(self) -> Option<Side> {
        match self {
            StepId::Target => Some(Side::Target),
            StepId::SourceDetect => Some(Side::Source),
            _ => None,
        }
    }

    pub const fn detecting(side: Side) -> StepId {
        match side {
            Side::Source => StepId::SourceDetect,
            Side::Target => StepId::Target,
        }
    }
}

impl TestId {
    pub const fn step(self) -> StepId {
        match self {
            TestId::Target => StepId::Target,
            TestId::Source => StepId::SourceAccess,
            TestId::Proxy => StepId::Cutover,
        }
    }
}

impl TableId {
    pub const fn title(self) -> Msg {
        match self {
            TableId::Accounts => Msg::TableAccounts,
            TableId::Domains => Msg::TableDomains,
            TableId::Lists => Msg::TableLists,
            TableId::Conflicts => Msg::TableConflicts,
            TableId::Detections => Msg::TableDetections,
            TableId::Preflight => Msg::TablePreflight,
            TableId::Dashboard => Msg::TableDashboard,
            TableId::Switch => Msg::TableSwitch,
            TableId::DomainChecklist => Msg::TableDomainChecklist,
            TableId::Verify => Msg::TableVerify,
            TableId::Losses => Msg::TableLosses,
        }
    }
}

impl GuideId {
    pub const fn title(self) -> Msg {
        match self {
            GuideId::StalwartSource => Msg::GuideStalwartSource,
            GuideId::DovecotMaster => Msg::GuideDovecotMaster,
            GuideId::DockerMailserver => Msg::GuideDockerMailserver,
            GuideId::Iredmail => Msg::GuideIredmail,
            GuideId::Mailcow => Msg::GuideMailcow,
            GuideId::Modoboa => Msg::GuideModoboa,
            GuideId::Mailu => Msg::GuideMailu,
            GuideId::MailInABox => Msg::GuideMailInABox,
            GuideId::Zimbra => Msg::GuideZimbra,
            GuideId::Exchange => Msg::GuideExchange,
            GuideId::Imap => Msg::GuideImap,
            GuideId::Csv => Msg::GuideCsv,
            GuideId::SplitDelivery => Msg::GuideSplitDelivery,
            GuideId::Proxy => Msg::GuideProxy,
            GuideId::MailMerge => Msg::GuideMailMerge,
            GuideId::Microsoft365 => Msg::GuideMicrosoft365,
            GuideId::Google => Msg::GuideGoogle,
        }
    }
}

impl ReportFormat {
    pub const fn label(self) -> Msg {
        match self {
            ReportFormat::Json => Msg::ReportJson,
            ReportFormat::Html => Msg::ReportHtml,
        }
    }
}

impl DownloadKind {
    pub const fn label(self) -> Msg {
        match self {
            DownloadKind::Plan => Msg::DownloadPlan,
            DownloadKind::TemporaryPasswords => Msg::DownloadTemporaryPasswords,
            DownloadKind::UsersCsv => Msg::DownloadUsersCsv,
            DownloadKind::UsersJson => Msg::DownloadUsersJson,
            DownloadKind::UsersLdif => Msg::DownloadUsersLdif,
            DownloadKind::Audit => Msg::DownloadAudit,
        }
    }
}

impl ActionId {
    pub const fn needs_confirm(self) -> bool {
        matches!(
            self,
            ActionId::Switch
                | ActionId::ContinueAnyway
                | ActionId::RetryStep
                | ActionId::ConfirmMx
                | ActionId::Rerun
                | ActionId::Finish
                | ActionId::Complete
                | ActionId::AcceptVerify
        )
    }

    pub const fn no_undo(self) -> Option<Msg> {
        match self {
            ActionId::Switch => Some(Msg::ConfirmNoUndoSwitch),
            ActionId::ConfirmMx => Some(Msg::ConfirmNoUndoMx),
            ActionId::Complete => Some(Msg::ConfirmNoUndoComplete),
            _ => None,
        }
    }

    pub const fn disabled_hint(self) -> Option<Msg> {
        match self {
            ActionId::Provision | ActionId::Run => Some(Msg::HintNeedsPreflight),
            ActionId::Verify => Some(Msg::HintNeedsCopied),
            ActionId::AcceptVerify => Some(Msg::HintNothingToAccept),
            ActionId::Complete => Some(Msg::HintNeedsVerified),
            ActionId::Finish => Some(Msg::HintNeedsClosed),
            _ => None,
        }
    }

    pub const fn takes_default_selection(self) -> bool {
        matches!(
            self,
            ActionId::Run
                | ActionId::RetryFailed
                | ActionId::Delta
                | ActionId::Pause
                | ActionId::Resume
                | ActionId::Verify
        )
    }

    pub const fn label(self) -> Msg {
        match self {
            ActionId::Discover => Msg::ActionDiscover,
            ActionId::Preflight => Msg::ActionPreflight,
            ActionId::Provision => Msg::ActionProvision,
            ActionId::Run => Msg::ActionRun,
            ActionId::RetryFailed => Msg::ActionRetryFailed,
            ActionId::Rerun => Msg::ActionRerun,
            ActionId::Delta => Msg::ActionDelta,
            ActionId::DeltaSweep => Msg::ActionDeltaSweep,
            ActionId::Pause => Msg::ActionPause,
            ActionId::Resume => Msg::ActionResume,
            ActionId::Stop => Msg::ActionStop,
            ActionId::Skip => Msg::ActionSkip,
            ActionId::Unskip => Msg::ActionUnskip,
            ActionId::Switch => Msg::ActionSwitch,
            ActionId::ContinueAnyway => Msg::ActionContinueAnyway,
            ActionId::RetryStep => Msg::ActionRetryStep,
            ActionId::ConfirmMx => Msg::ActionConfirmMx,
            ActionId::Verify => Msg::ActionVerify,
            ActionId::AcceptVerify => Msg::ActionAcceptVerify,
            ActionId::Complete => Msg::ActionComplete,
            ActionId::Finish => Msg::ActionFinish,
            ActionId::Pipeline => Msg::ActionPipeline,
        }
    }
}
