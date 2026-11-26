/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::path::Path;

use vandelay_connect::model::{Loss, Principal};
use vandelay_engine::error::Error;
use vandelay_engine::sync::{RunMode, RunOutcome, Summary};

use super::report::{Check, CheckCode, CheckStatus, NamedRole, SampleCount, SampleRow};
use crate::flow::wire::TypeKey;
use crate::jobs::{AccountId, import_account};
use crate::project::create_private_dir;
use crate::runner::JobCtx;
use crate::state::trash::remove_archive;
use crate::text::ExactText;

const SCRATCH_DIR: &str = "preflight";
const MAX_LISTED_LOSSES: usize = 10;
const SAMPLE_LOSSES_TAIL: &str = "; the other accounts are not tried here, and every account's losses are listed on Verify and report once it is copied";

pub(super) fn dry_run(
    ctx: &JobCtx,
    accounts: &[AccountId],
) -> Result<(Vec<SampleRow>, Option<Check>), Error> {
    if accounts.is_empty() {
        return Ok((Vec::new(), None));
    }
    let root = ctx.project.root();
    create_private_dir(&root.join(SCRATCH_DIR))?;
    let mut rows = Vec::with_capacity(accounts.len());
    let mut losses = Vec::new();
    let run = ctx.tag().run;
    let mut scratch = String::new();
    for &id in accounts {
        ctx.cancel.check()?;
        scratch.clear();
        let _ = write!(scratch, "{SCRATCH_DIR}/dry-run-{run}-{}.sqlite", id.get());
        rows.push(account(ctx, id, root, &scratch, &mut losses)?);
    }
    let check = check(&rows, &losses);
    Ok((rows, Some(check)))
}

fn account(
    ctx: &JobCtx,
    id: AccountId,
    root: &Path,
    scratch: &str,
    losses: &mut Vec<Loss>,
) -> Result<SampleRow, Error> {
    let principal = ctx.source_principal(id)?;
    let address = principal.address.as_str();
    if let Err(error) = remove_archive(root, scratch) {
        let error = Error::Io(error);
        return Ok(row(id, address, &Summary::default(), Some(&error)));
    }
    let run = import(ctx, id, &principal, &root.join(scratch), losses);
    let removed = remove_archive(root, scratch);
    let (summary, error) = match run {
        Ok(run) => (run.summary, run.error),
        Err(error) => (Summary::default(), Some(error)),
    };
    if matches!(error, Some(Error::Cancelled)) {
        return Err(Error::Cancelled);
    }
    let error = error.or_else(|| removed.err().map(Error::Io));
    Ok(row(id, address, &summary, error.as_ref()))
}

fn import(
    ctx: &JobCtx,
    id: AccountId,
    principal: &Principal,
    archive: &Path,
    losses: &mut Vec<Loss>,
) -> Result<RunOutcome, Error> {
    let (mut access, tls) =
        ctx.with_source(|connector, cx| Ok((connector.access(principal, cx)?, cx.tls.clone())))?;
    losses.append(&mut access.losses);
    Ok(import_account(
        ctx,
        id,
        principal,
        access.imports,
        &tls,
        archive,
        RunMode::DryRun,
    ))
}

fn row(account: AccountId, address: &str, summary: &Summary, error: Option<&Error>) -> SampleRow {
    let mut counts: Box<[SampleCount]> = summary
        .plan
        .iter()
        .map(|&(ty, counts)| SampleCount {
            ty: TypeKey(ty),
            counts,
        })
        .collect();
    counts.sort_unstable_by_key(|count| count.ty.0.index());
    let failed = match (error, summary.failed()) {
        (Some(error), _) => Some(ExactText::boxed(error)),
        (None, 0) => None,
        (None, unread) => Some(format!("{unread} folders or items could not be read").into()),
    };
    SampleRow {
        account,
        address: address.into(),
        counts,
        failed,
        named_roles: summary
            .named_roles
            .iter()
            .map(|(folder, role)| NamedRole {
                folder: folder.clone(),
                role: (*role).into(),
            })
            .collect(),
    }
}

fn check(rows: &[SampleRow], losses: &[Loss]) -> Check {
    let sampled = rows.len();
    let failed = rows.iter().filter(|row| row.failed.is_some()).count();
    let noun = if sampled == 1 { "account" } else { "accounts" };
    let mut check = match failed {
        0 => Check::new(
            CheckCode::DryRun,
            CheckStatus::Ok,
            format!("dry run of {sampled} sample {noun} completed").into(),
            rows.iter().map(|row| row.account),
        ),
        _ => Check::new(
            CheckCode::DryRun,
            CheckStatus::Warn,
            format!("dry run failed for {failed} of {sampled} sample {noun}; see the sample rows")
                .into(),
            rows.iter()
                .filter(|row| row.failed.is_some())
                .map(|row| row.account),
        ),
    };
    if let Some((first, rest)) = losses.split_first() {
        let mut detail = String::from(check.detail);
        let _ = write!(
            detail,
            "; the copy of the sample {noun} will record {} {}: {}",
            losses.len(),
            if losses.len() == 1 { "loss" } else { "losses" },
            first.detail
        );
        for loss in rest.iter().take(MAX_LISTED_LOSSES - 1) {
            let _ = write!(detail, "; {}", loss.detail);
        }
        if losses.len() > MAX_LISTED_LOSSES {
            let _ = write!(detail, "; and {} more", losses.len() - MAX_LISTED_LOSSES);
        }
        detail.push_str(SAMPLE_LOSSES_TAIL);
        check.detail = detail.into_boxed_str();
        check.status = check.status.max(CheckStatus::Warn);
    }
    check
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/sample/tests.rs"]
mod tests;
