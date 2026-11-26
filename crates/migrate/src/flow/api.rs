/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::path::{Path, PathBuf};

use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::OffsetDateTime;
pub use vandelay_connect::detect::Side;
use vandelay_engine::error::{Error, ExitStatus};
use vandelay_engine::logging::LogLevel;
use zeroize::Zeroizing;

use crate::jobs::{AccountId, TaskId, VerifyDepth};
use crate::plan::Scope;
use crate::preflight::SampleSize;

pub use super::confirmation::Confirmation;
use super::fields::FieldId;
use super::id::{ActionId, DownloadKind, ReportFormat, StepId, TableId, TestId, named_ids};
use super::msg::{Arg, Args, Msg};
use super::pending::RunnerState;
use super::table::{Page, PageRef, SelectBy, SelectionRef, TableQuery};
use super::value::{FieldEdit, Kind, Value};
use super::view::StepView;
use super::wire::{LogLevelDef, ObjectKey};

pub const PROTOCOL_VERSION: u32 = 1;
pub const PROTOCOL_DIGEST: u64 = 0x0c7e_4215_1b22_ecce;

const MAX_LOGIN: u16 = 256;

named_ids! {
    OverrideKey {
        Target => "target",
        LoginForms => "login_forms",
        FoldersInclude => "folders.include",
        FoldersExclude => "folders.exclude",
        TemporaryPassword => "temporary_password",
        Skip => "skip",
    }
}

impl OverrideKey {
    pub const fn kind(self) -> Kind {
        match self {
            OverrideKey::Target => Kind::Email,
            OverrideKey::LoginForms => Kind::List { max: MAX_LOGIN },
            OverrideKey::FoldersInclude | OverrideKey::FoldersExclude => Kind::Regexes,
            OverrideKey::TemporaryPassword | OverrideKey::Skip => Kind::Bool,
        }
    }

    pub const fn label(self) -> Msg {
        match self {
            OverrideKey::Target => Msg::OverrideKeyTarget,
            OverrideKey::LoginForms => Msg::OverrideKeyLoginForms,
            OverrideKey::FoldersInclude => Msg::OverrideKeyFoldersInclude,
            OverrideKey::FoldersExclude => Msg::OverrideKeyFoldersExclude,
            OverrideKey::TemporaryPassword => Msg::OverrideKeyTemporaryPassword,
            OverrideKey::Skip => Msg::OverrideKeySkip,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum AccountRef {
    Id(AccountId),
    Address(Box<str>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideEdit {
    pub key: OverrideKey,
    pub value: Value,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(value: String) -> Secret {
        Secret(Zeroizing::new(value))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Secret, D::Error> {
        String::deserialize(deserializer).map(Secret::new)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum UnlockSecret {
    Passphrase(Secret),
    KeyFile(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum ActionOn {
    Accounts(SelectionRef),
    Domain(Box<str>),
    Project,
}

named_ids! {
    FinishStep {
        CatchAll => "catch-all",
        AllowedIp => "allowed-ip",
        Archives => "archives",
        Vault => "vault",
    }
}

const _: () = assert!(FinishStep::ALL.len() < u8::BITS as usize);

#[derive(Deserialize)]
pub(crate) enum StoredFinishStep {
    #[serde(rename = "grants")]
    Retired,
    #[serde(untagged)]
    Step(FinishStep),
}

impl FinishStep {
    pub const fn label(self) -> Msg {
        match self {
            FinishStep::CatchAll => Msg::FinishCatchAll,
            FinishStep::AllowedIp => Msg::FinishAllowedIp,
            FinishStep::Archives => Msg::FinishArchives,
            FinishStep::Vault => Msg::FinishVault,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct FinishSteps(u8);

impl FinishSteps {
    pub const NONE: FinishSteps = FinishSteps(0);
    pub const ALL: FinishSteps = FinishSteps((1 << FinishStep::ALL.len()) - 1);
    pub const DEFAULT: FinishSteps = FinishSteps::NONE
        .with(FinishStep::CatchAll)
        .with(FinishStep::AllowedIp);

    const fn bit(step: FinishStep) -> u8 {
        1 << step as u8
    }

    #[must_use]
    pub const fn with(self, step: FinishStep) -> FinishSteps {
        FinishSteps(self.0 | FinishSteps::bit(step))
    }

    pub const fn contains(self, step: FinishStep) -> bool {
        self.0 & FinishSteps::bit(step) != 0
    }

    #[must_use]
    pub const fn intersect(self, other: FinishSteps) -> FinishSteps {
        FinishSteps(self.0 & other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(super) fn deserialize_allow_empty<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<FinishSteps, D::Error> {
        deserializer.deserialize_seq(StepsVisitor { allow_empty: true })
    }

    pub fn iter(self) -> impl Iterator<Item = FinishStep> {
        FinishStep::ALL
            .iter()
            .copied()
            .filter(move |step| self.contains(*step))
    }
}

impl FromIterator<FinishStep> for FinishSteps {
    fn from_iter<I: IntoIterator<Item = FinishStep>>(steps: I) -> FinishSteps {
        steps.into_iter().fold(FinishSteps::NONE, FinishSteps::with)
    }
}

impl Serialize for FinishSteps {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

struct StepsVisitor {
    allow_empty: bool,
}

impl<'de> Visitor<'de> for StepsVisitor {
    type Value = FinishSteps;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of finish step names")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<FinishSteps, A::Error> {
        let mut steps = FinishSteps::NONE;
        let mut listed = false;
        while let Some(stored) = seq.next_element::<StoredFinishStep>()? {
            listed = true;
            if let StoredFinishStep::Step(step) = stored {
                steps = steps.with(step);
            }
        }
        if !listed && !self.allow_empty {
            return Err(A::Error::invalid_length(
                0,
                &"a non-empty list of finish step names",
            ));
        }
        Ok(steps)
    }
}

impl<'de> Deserialize<'de> for FinishSteps {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<FinishSteps, D::Error> {
        deserializer.deserialize_seq(StepsVisitor { allow_empty: false })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum ActionChoice {
    None,
    Depth(VerifyDepth),
    Finish { steps: FinishSteps },
    PasswordsDelivered,
    Sample(SampleSize),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Actor {
    Cli { user: Box<str>, host: Box<str> },
    Tui { user: Box<str>, host: Box<str> },
    Web { session: Box<str> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Request {
    Projects,
    CreateProject {
        dir: PathBuf,
        scope: Scope,
    },
    Open {
        dir: PathBuf,
    },
    Step {
        step: StepId,
    },
    Edit {
        step: StepId,
        edits: Vec<FieldEdit>,
    },
    Override {
        account: AccountRef,
        edits: Vec<OverrideEdit>,
    },
    Detect {
        input: Box<str>,
        side: Side,
    },
    Test {
        what: TestId,
    },
    Query {
        table: TableId,
        query: TableQuery,
    },
    Select {
        table: TableId,
        by: SelectBy,
    },
    Action {
        action: ActionId,
        on: ActionOn,
        choice: ActionChoice,
        confirm: Option<Confirmation>,
    },
    Inspect {
        account: AccountRef,
        target: Option<ObjectKey>,
        page: PageRef,
    },
    Unlock {
        secret: UnlockSecret,
    },
    ProvideSecret {
        prompt: u64,
        key: Box<str>,
        value: Secret,
    },
    ReloadPlan,
    DiscardPlanChanges,
    Account {
        id: AccountRef,
    },
    AccountLog {
        id: AccountRef,
        after: u64,
    },
    Report {
        format: ReportFormat,
    },
    Download {
        kind: DownloadKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_dn: Option<Box<str>>,
        #[serde(default, skip_serializing_if = "is_false")]
        temp_passwords: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passphrase: Option<Secret>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub dir: PathBuf,
    pub id: Box<str>,
    pub scope: Scope,
    pub step: StepId,
    pub runner: Option<RunnerState>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub finished: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Box<ApiError>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub seq: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    #[serde(with = "LogLevelDef")]
    pub level: LogLevel,
    pub text: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef {
    pub path: Box<Path>,
    pub media_type: Box<str>,
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub warnings: Box<[Box<str>]>,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum Response {
    Projects(Vec<ProjectEntry>),
    Step(Box<StepView>),
    Page(Box<Page>),
    Accepted {
        tasks: Vec<TaskId>,
        #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
        accounts: Box<[AccountId]>,
    },
    Log {
        lines: Vec<LogLine>,
        next: u64,
    },
    Inspect(Box<str>),
    File(FileRef),
    Done {
        #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
        warnings: Box<[Box<str>]>,
    },
    Error(Box<ApiError>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApiErrorKind {
    Usage,
    Invalid,
    NotFound,
    Busy,
    Locked,
    Refused,
    Connection,
    Account,
    SourceChange,
    Partial,
    PruneAborted,
    Archive,
    Interrupted,
    Internal,
}

impl ApiErrorKind {
    pub const ALL: [ApiErrorKind; 14] = [
        ApiErrorKind::Usage,
        ApiErrorKind::Invalid,
        ApiErrorKind::NotFound,
        ApiErrorKind::Busy,
        ApiErrorKind::Locked,
        ApiErrorKind::Refused,
        ApiErrorKind::Connection,
        ApiErrorKind::Account,
        ApiErrorKind::SourceChange,
        ApiErrorKind::Partial,
        ApiErrorKind::PruneAborted,
        ApiErrorKind::Archive,
        ApiErrorKind::Interrupted,
        ApiErrorKind::Internal,
    ];

    pub const fn exit_status(self) -> ExitStatus {
        match self {
            ApiErrorKind::Usage
            | ApiErrorKind::Invalid
            | ApiErrorKind::NotFound
            | ApiErrorKind::Busy
            | ApiErrorKind::Locked
            | ApiErrorKind::Refused => ExitStatus::Usage,
            ApiErrorKind::Connection => ExitStatus::Connection,
            ApiErrorKind::Account => ExitStatus::Account,
            ApiErrorKind::SourceChange => ExitStatus::SourceChange,
            ApiErrorKind::Partial => ExitStatus::Partial,
            ApiErrorKind::PruneAborted => ExitStatus::PruneAborted,
            ApiErrorKind::Archive | ApiErrorKind::Internal => ExitStatus::Archive,
            ApiErrorKind::Interrupted => ExitStatus::Interrupted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub kind: ApiErrorKind,
    pub msg: Msg,
    pub args: Args,
    pub field: Option<FieldId>,
}

impl ApiError {
    pub fn new(kind: ApiErrorKind, msg: Msg, args: Args) -> ApiError {
        ApiError {
            kind,
            msg,
            args,
            field: None,
        }
    }

    pub fn confirmation(&self) -> Option<Confirmation> {
        match (self.kind, self.msg, &*self.args) {
            (
                ApiErrorKind::Refused,
                Msg::ErrorConfirm | Msg::ErrorConfirmChanged,
                [count, token, ..],
            ) => Confirmation::from_args(count, token),
            _ => None,
        }
    }
}

impl Request {
    pub const fn action(&self) -> Option<ActionId> {
        match self {
            Request::Action { action, .. } => Some(*action),
            _ => None,
        }
    }

    pub fn set_confirm(&mut self, confirmation: Confirmation) {
        if let Request::Action { confirm, .. } = self {
            *confirm = Some(confirmation);
        }
    }
}

impl From<&Error> for ApiError {
    fn from(error: &Error) -> ApiError {
        let kind = match error {
            Error::Usage(_) => ApiErrorKind::Usage,
            Error::Connection(_) => ApiErrorKind::Connection,
            Error::Account(_) => ApiErrorKind::Account,
            Error::SourceChange(_) => ApiErrorKind::SourceChange,
            Error::Partial(_) => ApiErrorKind::Partial,
            Error::PruneAborted | Error::PruneUnconfirmed => ApiErrorKind::PruneAborted,
            Error::Db(_) | Error::Io(_) => ApiErrorKind::Archive,
            Error::Cancelled => ApiErrorKind::Interrupted,
        };
        ApiError::new(kind, Msg::ErrorEngine, Box::new([Arg::display(error)]))
    }
}

const _: () = assert!(size_of::<Request>() <= 64);
const _: () = assert!(size_of::<Response>() <= 56);
