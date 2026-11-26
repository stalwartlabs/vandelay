/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt::Write;
use std::iter;

use rusqlite::Transaction;
use vandelay_connect::error::ConnectError;
use vandelay_connect::exchange::ExchangeError;
use vandelay_connect::model::{
    Access, AccessCheck, LoginForm, Method, PrincipalKind, Reason, Sample, SampleAccount,
};
use vandelay_connect::{Connector, Cx, Principal};
use vandelay_engine::error::Error;

use super::report::{Check, CheckCode, CheckStatus};
use crate::jobs::discover::engine_error;
use crate::jobs::{AccountId, Server};
use crate::plan::Scope;
use crate::project::ProjectError;
use crate::runner::JobCtx;
use crate::scheduler::{OPEN_ACCOUNT, open_account, principal_kind_code};
use crate::text::ExactText;

const USER: &str = principal_kind_code(&PrincipalKind::User);
const SAMPLE_ACCOUNTS: &str = concat!(
    "SELECT a.id FROM accounts a JOIN principals p ON p.id = a.principal WHERE ",
    open_account!(),
    " AND p.kind = ?4 AND p.disabled = 0 \
     AND coalesce(json_extract(a.hold, '$.sourceGone'), 0) = 0 ORDER BY a.id"
);
const NO_SAMPLE: &str = "no selected user account to test the source login on";
const NO_LISTED_SAMPLE: &str =
    "the account listing names no enabled user account to test the source login on";
const NOT_LISTED: &str = " is not listed by the source account listing, so the source login was not tested on it; check the account address";
const NOT_ENABLED_USER: &str = " is not an enabled user mailbox, so the source login was not tested on it; pre-flight tests the selected accounts";
const ACCOUNT_UNNAMED: &str = "the source lists several user accounts: the source login is tested by pre-flight on the account named in the next step";
const PER_ACCOUNT_LATER: &str = "the access to each account's data is tested by pre-flight once Discover (next step) found the accounts and they are selected";
const NOT_CONTACTED: &str = "the source server was not contacted: for this system the first connection is made by Discover (next step)";
const IMAP_SURFACE: &str = "IMAP server";
const MAIL_SURFACE: &str = "mail access";
const DISCOVERY_SURFACE: &str = "account listing";
const MASTER_HINT: &str = "; a Dovecot with the ACL plugin hides every folder from a master login \
     unless acl_user is set to the user (Dovecot 2.3: plugin { acl_user = %u }; 2.4: acl_user = %{user}), \
     master_user is overridden (2.3: plugin { master_user = %u }; 2.4: userdb_fields { master_user = %{user} }), \
     or a global ACL grants the master user lr";
const OWN_HINT: &str = "; check the account on the source server";
const IMPERSONATION_HINT: &str = "; check that the mailbox exists on the Exchange server and is in the management scope of the service account's ApplicationImpersonation role";

const OUT_OF_SCOPE_TRIES: usize = 20;
const OUT_OF_SCOPE_LISTED: usize = 10;
const OUT_OF_SCOPE_REASON_ONE: &str =
    ": the service account may not impersonate this mailbox on the Exchange server";
const OUT_OF_SCOPE_REASON: &str =
    ": the service account may not impersonate these mailboxes on the Exchange server";
const OUT_OF_SCOPE_REMEDY_ONE: &str = ": add it to the management scope of the service account's \
     ApplicationImpersonation role and run pre-flight again, or untick it on Accounts";
const OUT_OF_SCOPE_REMEDY: &str = ": add them to the management scope of the service account's \
     ApplicationImpersonation role and run pre-flight again, or untick them on Accounts";

#[derive(Debug, Clone, Copy)]
enum Tested {
    Selected,
    Listed,
    Account,
}

impl Tested {
    const fn prefix(self) -> &'static str {
        match self {
            Tested::Selected => "tested on one selected account, ",
            Tested::Listed => "tested on one account of the source listing, ",
            Tested::Account => "tested on the account ",
        }
    }
}

#[derive(Debug)]
pub(super) enum SourceAccess {
    Passed,
    NotPassed,
    Skipped(Box<str>),
    OutOfScope { address: Box<str> },
    Failed(Error),
}

impl SourceAccess {
    fn of(status: CheckStatus) -> SourceAccess {
        match status {
            CheckStatus::Error => SourceAccess::NotPassed,
            CheckStatus::Ok | CheckStatus::Warn => SourceAccess::Passed,
        }
    }

    pub(super) fn refused(&self) -> Option<Server> {
        match self {
            SourceAccess::Failed(error) => Server::Source.refusing(Some(error)),
            SourceAccess::Passed
            | SourceAccess::NotPassed
            | SourceAccess::Skipped(_)
            | SourceAccess::OutOfScope { .. } => None,
        }
    }

    pub(super) fn into_error(self) -> Option<Error> {
        match self {
            SourceAccess::Failed(error) => Some(error),
            SourceAccess::Passed
            | SourceAccess::NotPassed
            | SourceAccess::Skipped(_)
            | SourceAccess::OutOfScope { .. } => None,
        }
    }
}

#[derive(Default)]
struct OutOfScope {
    accounts: Vec<AccountId>,
    detail: String,
    tried: usize,
}

impl OutOfScope {
    fn add(&mut self, id: AccountId, address: &str) {
        if self.accounts.len() < OUT_OF_SCOPE_LISTED {
            if !self.accounts.is_empty() {
                self.detail.push_str(", ");
            }
            self.detail.push_str(address);
        }
        self.accounts.push(id);
    }

    fn into_check(self, candidates: usize) -> Option<Check> {
        if self.accounts.is_empty() {
            return None;
        }
        let count = self.accounts.len();
        let mut detail = self.detail;
        if count > OUT_OF_SCOPE_LISTED {
            detail.push_str(", ...");
        }
        let noun = |n: usize| if n == 1 { "account" } else { "accounts" };
        let (reason, remedy) = if count == 1 {
            (OUT_OF_SCOPE_REASON_ONE, OUT_OF_SCOPE_REMEDY_ONE)
        } else {
            (OUT_OF_SCOPE_REASON, OUT_OF_SCOPE_REMEDY)
        };
        detail.push_str(reason);
        if self.tried >= candidates {
            let _ = write!(
                detail,
                "; {count} of the {candidates} selected {} cannot be read",
                noun(candidates)
            );
        } else {
            let untried = candidates - self.tried;
            let _ = write!(
                detail,
                "; {count} of the first {} selected {} tried cannot be read, \
                 {untried} more not tried",
                self.tried,
                noun(self.tried)
            );
        }
        detail.push_str(remedy);
        Some(Check::new(
            CheckCode::SourceAccess,
            CheckStatus::Error,
            detail.into_boxed_str(),
            self.accounts,
        ))
    }
}

pub(super) fn answering<'a>(
    ctx: &JobCtx,
    candidates: &'a [AccountId],
    out: &mut Vec<Check>,
) -> Result<(SourceAccess, Cow<'a, [AccountId]>), Error> {
    let at = out.len();
    let mut first_skipped = None;
    let mut skipped = Vec::new();
    let mut out_of_scope = OutOfScope::default();
    let mut untried = candidates.iter();
    let (source, answered) = loop {
        let rest = untried.as_slice();
        let next = untried.next().copied();
        out_of_scope.tried += usize::from(next.is_some());
        match access(ctx, next, out)? {
            SourceAccess::Skipped(detail) => {
                first_skipped.get_or_insert(detail);
                skipped.extend(next);
            }
            SourceAccess::OutOfScope { address } => {
                if let Some(id) = next {
                    out_of_scope.add(id, &address);
                }
                if out_of_scope.accounts.len() >= OUT_OF_SCOPE_TRIES {
                    break (SourceAccess::NotPassed, untried.as_slice());
                }
            }
            source => break (source, rest),
        }
    };
    let mut answered = Cow::Borrowed(answered);
    if !out_of_scope.accounts.is_empty() && matches!(source, SourceAccess::Passed) {
        let first = out_of_scope.accounts.len();
        for &id in untried.take(OUT_OF_SCOPE_TRIES.saturating_sub(out_of_scope.tried)) {
            out_of_scope.tried += 1;
            if let Some(address) = refused(ctx, id)? {
                out_of_scope.add(id, &address);
            }
        }
        if let Some(found) = out_of_scope
            .accounts
            .get(first..)
            .filter(|found| !found.is_empty())
        {
            answered = Cow::Owned(
                answered
                    .iter()
                    .copied()
                    .filter(|id| !found.contains(id))
                    .collect(),
            );
        }
    }
    let out_of_scope = out_of_scope.into_check(candidates.len());
    if let Some(check) = out_of_scope {
        out.insert(at, check);
    }
    if let Some(first) = first_skipped {
        let mut detail = String::from(first);
        let others = skipped.len().saturating_sub(1);
        if others > 0 {
            let noun = if others == 1 { "account" } else { "accounts" };
            let _ = write!(
                detail,
                "; the sign-in test also skipped {others} other {noun} that cannot sign in"
            );
        }
        let warn = Check::new(
            CheckCode::SourceAccess,
            CheckStatus::Warn,
            detail.into_boxed_str(),
            skipped,
        );
        out.insert(at, warn);
    }
    Ok((source, answered))
}

fn access(
    ctx: &JobCtx,
    sample: Option<AccountId>,
    out: &mut Vec<Check>,
) -> Result<SourceAccess, Error> {
    if let Err(issue) = ctx.plan.source() {
        out.push(Check::detail(
            CheckCode::SourceAccess,
            CheckStatus::Error,
            ExactText::boxed(&issue),
        ));
        return Ok(SourceAccess::NotPassed);
    }
    let Some(id) = sample else {
        out.push(Check::detail(
            CheckCode::SourceAccess,
            CheckStatus::Warn,
            NO_SAMPLE.into(),
        ));
        return Ok(SourceAccess::NotPassed);
    };
    let principal = ctx.source_principal(id)?;
    let checked = ctx.with_source(|connector, cx| sign_in(connector, &principal, cx));
    ctx.cancel.check()?;
    let address = principal.address.as_str();
    match SignIn::of(Tested::Selected, address, checked)? {
        SignIn::Unread(Unread::Skipped, text) => Ok(SourceAccess::Skipped(text.into_boxed_str())),
        SignIn::Unread(Unread::OutOfScope, _) => Ok(SourceAccess::OutOfScope {
            address: address.into(),
        }),
        SignIn::Checked {
            status,
            detail,
            outcome,
        } => {
            out.push(Check::new(
                CheckCode::SourceAccess,
                status,
                detail.into_boxed_str(),
                iter::once(id),
            ));
            Ok(outcome)
        }
    }
}

type Checked = Result<AccessCheck, (Unread, String)>;

fn sign_in(
    connector: &Connector,
    principal: &Principal,
    cx: &Cx<'_>,
) -> Result<Checked, ConnectError> {
    match connector.check_access(principal, cx) {
        Ok(check) => Ok(Ok(check)),
        Err(error) if skips(&error) => Ok(Err((Unread::Skipped, error.to_string()))),
        Err(error) if out_of_scope(&error) => Ok(Err((Unread::OutOfScope, error.to_string()))),
        Err(error) => Err(error),
    }
}

enum SignIn {
    Checked {
        status: CheckStatus,
        detail: String,
        outcome: SourceAccess,
    },
    Unread(Unread, String),
}

impl SignIn {
    fn of(tested: Tested, address: &str, checked: Result<Checked, Error>) -> Result<SignIn, Error> {
        Ok(match checked {
            Ok(Ok(check)) => {
                let (status, detail) = verdict(tested, address, &check);
                SignIn::Checked {
                    status,
                    detail,
                    outcome: SourceAccess::of(status),
                }
            }
            Ok(Err((unread, text))) => SignIn::Unread(unread, text),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => SignIn::Checked {
                status: CheckStatus::Error,
                detail: format!("{}{address}: {error}", tested.prefix()),
                outcome: SourceAccess::Failed(error),
            },
        })
    }
}

fn refused(ctx: &JobCtx, id: AccountId) -> Result<Option<Box<str>>, Error> {
    let principal = ctx.source_principal(id)?;
    let checked = ctx.with_source(
        |connector, cx| match connector.check_access(&principal, cx) {
            Err(error) if out_of_scope(&error) => Ok(true),
            Ok(_) | Err(_) => Ok(false),
        },
    );
    ctx.cancel.check()?;
    Ok(match checked {
        Ok(true) => Some(principal.address.as_str().into()),
        Ok(false) | Err(_) => None,
    })
}

pub(super) fn reachable(ctx: &JobCtx, out: &mut Vec<Check>) -> Result<SourceAccess, Error> {
    if let Err(issue) = ctx.plan.source() {
        out.push(Check::detail(
            CheckCode::SourceAccess,
            CheckStatus::Error,
            ExactText::boxed(&issue),
        ));
        return Ok(SourceAccess::NotPassed);
    }
    let probed = ctx.with_source(|connector, cx| connector.probe(cx));
    ctx.cancel.check()?;
    let surfaces = match probed {
        Ok(capabilities) => capabilities.surfaces,
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(error) => {
            out.push(Check::detail(
                CheckCode::SourceAccess,
                CheckStatus::Error,
                ExactText::boxed(&error),
            ));
            return Ok(SourceAccess::Failed(error));
        }
    };
    let mail_answered = matches!(surfaces.mail, Access::Yes(_));
    let listing_answered = matches!(
        surfaces.discovery,
        Access::Yes(
            Method::RestApi | Method::GoogleDirectory | Method::ZimbraAdmin | Method::Graph
        )
    );
    let mail_surface = match surfaces.mail {
        Access::Yes(Method::Imap | Method::ImapMaster) => IMAP_SURFACE,
        _ => MAIL_SURFACE,
    };
    let mut status = CheckStatus::Ok;
    let reported = out.len();
    for (surface, access, answered) in [
        (mail_surface, &surfaces.mail, mail_answered),
        (DISCOVERY_SURFACE, &surfaces.discovery, listing_answered),
    ] {
        let (found, detail) = match access {
            Access::No(Reason::Failed(reason)) => {
                status = CheckStatus::Error;
                (CheckStatus::Error, format!("{surface}: {reason}"))
            }
            _ if answered => (CheckStatus::Ok, format!("{surface}: answered")),
            _ => continue,
        };
        out.push(Check::detail(
            CheckCode::SourceAccess,
            found,
            detail.into_boxed_str(),
        ));
    }
    if status == CheckStatus::Error {
        return Ok(SourceAccess::NotPassed);
    }
    let (sample, tested) = match (ctx.plan.scope, &ctx.plan.selection.account) {
        (Scope::Server, _) => (Sample::AnyUser, Tested::Listed),
        (Scope::Account, Some(named)) => (Sample::Named(named), Tested::Account),
        (Scope::Account, None) => (Sample::OnlyUser, Tested::Account),
    };
    let listed = ctx.with_source(|connector, cx| {
        Ok(match connector.sample_account(sample, cx)? {
            SampleAccount::Listed(principal) => {
                let checked = sign_in(connector, &principal, cx).map_err(engine_error);
                Some(Ok((principal, checked)))
            }
            SampleAccount::Empty => Some(Err(Cow::Borrowed(NO_LISTED_SAMPLE))),
            SampleAccount::NotListed => Some(Err(match sample {
                Sample::Named(named) => Cow::Owned(format!("{named}{NOT_LISTED}")),
                Sample::AnyUser | Sample::OnlyUser => Cow::Borrowed(NO_LISTED_SAMPLE),
            })),
            SampleAccount::NotEnabledUser(address) => {
                Some(Err(Cow::Owned(format!("{address}{NOT_ENABLED_USER}"))))
            }
            SampleAccount::Unnamed => Some(Err(Cow::Borrowed(ACCOUNT_UNNAMED))),
            SampleAccount::Unsampled => None,
        })
    });
    ctx.cancel.check()?;
    let (found, detail) = match listed {
        Ok(Some(Ok((principal, checked)))) => {
            let address = principal.address.as_str();
            match SignIn::of(tested, address, checked)? {
                SignIn::Checked {
                    outcome: SourceAccess::Failed(error),
                    detail,
                    ..
                } => {
                    out.push(Check::detail(
                        CheckCode::SourceAccess,
                        CheckStatus::Error,
                        detail.into_boxed_str(),
                    ));
                    return Ok(SourceAccess::Failed(error));
                }
                SignIn::Checked { status, detail, .. } => (status, Cow::Owned(detail)),
                SignIn::Unread(_, text) => (
                    CheckStatus::Warn,
                    Cow::Owned(format!("{}{address}: {text}", tested.prefix())),
                ),
            }
        }
        Ok(Some(Err(missing))) => (CheckStatus::Warn, missing),
        Ok(None) if out.len() == reported => (CheckStatus::Warn, Cow::Borrowed(NOT_CONTACTED)),
        Ok(None) => (CheckStatus::Warn, Cow::Borrowed(PER_ACCOUNT_LATER)),
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(error) => {
            out.push(Check::detail(
                CheckCode::SourceAccess,
                CheckStatus::Error,
                format!("{DISCOVERY_SURFACE}: {error}").into_boxed_str(),
            ));
            return Ok(SourceAccess::Failed(error));
        }
    };
    out.push(Check::detail(CheckCode::SourceAccess, found, detail.into()));
    Ok(SourceAccess::of(status.max(found)))
}

pub(super) fn sample_accounts(tx: &Transaction<'_>) -> Result<Vec<AccountId>, ProjectError> {
    let [discovered, completed, skipped] = OPEN_ACCOUNT;
    let mut select = tx.prepare_cached(SAMPLE_ACCOUNTS)?;
    let rows = select.query_map((discovered, completed, skipped, USER), |row| {
        row.get(0).map(AccountId::new)
    })?;
    rows.map(|row| row.map_err(ProjectError::from)).collect()
}

enum Unread {
    Skipped,
    OutOfScope,
}

fn out_of_scope(error: &ConnectError) -> bool {
    matches!(
        error,
        ConnectError::Exchange(ExchangeError::ImpersonationRefused(_))
    )
}

fn skips(error: &ConnectError) -> bool {
    matches!(
        error,
        ConnectError::DisabledSinceDiscovery(_)
            | ConnectError::LoginNameRefused(_)
            | ConnectError::NoMailAccess { .. }
    )
}

fn verdict(tested: Tested, address: &str, check: &AccessCheck) -> (CheckStatus, String) {
    let mut detail = format!(
        "{}{address}: signed in {}",
        tested.prefix(),
        login(check.login)
    );
    let missing = match (check.inbox, check.folders) {
        (_, 0) => Some("no folder was listed"),
        (false, _) => Some("INBOX was not listed"),
        (true, _) => None,
    };
    let mut status = match missing {
        None => {
            let noun = if check.folders == 1 {
                "folder"
            } else {
                "folders"
            };
            let _ = write!(
                detail,
                ", {} {noun} listed, INBOX among them",
                check.folders
            );
            CheckStatus::Ok
        }
        Some(missing) => {
            let _ = write!(detail, " but {missing}");
            detail.push_str(match check.login {
                LoginForm::MasterSeparator(_) | LoginForm::MasterAuthzid => MASTER_HINT,
                LoginForm::Own | LoginForm::Token | LoginForm::Passwordless => OWN_HINT,
                LoginForm::Impersonation => IMPERSONATION_HINT,
            });
            CheckStatus::Error
        }
    };
    match &check.sieve {
        Access::No(Reason::Failed(reason)) => {
            let _ = write!(detail, "; ManageSieve sign-in failed: {reason}");
            status = CheckStatus::Error;
        }
        Access::Yes(_) => detail.push_str("; ManageSieve signed in"),
        Access::No(_) | Access::Untested => {}
    }
    (status, detail)
}

fn login(form: LoginForm) -> &'static str {
    match form {
        LoginForm::Own => "with its own credentials",
        LoginForm::MasterSeparator(_) => "as the master user (login separator)",
        LoginForm::MasterAuthzid => "as the master user (authorization identity)",
        LoginForm::Token => "with a token",
        LoginForm::Passwordless => "without a password, from inside the Mailu network",
        LoginForm::Impersonation => "as the impersonating service account",
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/source/tests.rs"]
mod tests;
