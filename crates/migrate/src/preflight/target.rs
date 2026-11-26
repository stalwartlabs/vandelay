/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use vandelay_engine::error::Error;
use vandelay_engine::jmap::error::JmapError;
use vandelay_engine::net::http::LoggedUrl;
use vandelay_engine::rules::RuleCaps;
use vandelay_stalwart::client::XClient;
use vandelay_stalwart::detect::{Edition, Need, TargetInfo, TargetVersion};
use vandelay_stalwart::error::StalwartError;

use super::report::{Check, CheckCode, CheckStatus};
use crate::flow::datum::write_bytes;
use crate::jobs::stalwart_error;
use crate::runner::{JobCtx, SecretError, TargetConnectError};
use crate::text::ExactText;

const PRE_1_2: &str = "Stalwart is older than 1.2: upgrade Stalwart, or migrate account by account \
     with vandelay import and vandelay export, which work with any JMAP server";

pub(super) enum Target {
    Absent,
    Usable(Box<XClient>),
    Unusable,
    Failed(Error),
}

impl Target {
    pub(super) fn failed(&self) -> bool {
        matches!(self, Target::Failed(_))
    }

    pub(super) fn into_error(self) -> Option<Error> {
        match self {
            Target::Failed(error) => Some(error),
            Target::Absent | Target::Usable(_) | Target::Unusable => None,
        }
    }
}

pub(super) fn checks(ctx: &JobCtx, out: &mut Vec<Check>) -> Result<Target, Error> {
    let target = match ctx.plan.target() {
        Ok(target) => target,
        Err(issue) => {
            out.push(Check::detail(
                CheckCode::TargetReachable,
                CheckStatus::Error,
                ExactText::boxed(&issue),
            ));
            return Ok(Target::Absent);
        }
    };
    let connected = match ctx.target_connect() {
        Ok(connect) => XClient::connect(connect.url.as_str(), connect.auth, connect.options)
            .map_err(target_error),
        Err(TargetConnectError::Secret(SecretError::Cancelled { .. })) => {
            return Err(Error::Cancelled);
        }
        Err(error) => Err(Error::Usage(error.to_string())),
    };
    ctx.cancel.check()?;
    let client = match connected {
        Ok(client) => client,
        Err(error) => {
            out.push(Check::detail(
                CheckCode::TargetReachable,
                CheckStatus::Error,
                ExactText::boxed(&error),
            ));
            return Ok(Target::Failed(error));
        }
    };
    out.push(Check::detail(
        CheckCode::TargetReachable,
        CheckStatus::Ok,
        format!("{} answers as Stalwart", LoggedUrl(target.url.as_str())).into(),
    ));
    let detected = client.target_info();
    ctx.cancel.check()?;
    match detected {
        Ok(info) => {
            let first = out.len();
            verdicts(&info, AllowIp::of(target.allow_ip), out);
            let blocked = out
                .iter()
                .skip(first)
                .any(|check| check.status == CheckStatus::Error);
            Ok(if blocked {
                Target::Unusable
            } else {
                Target::Usable(Box::new(client))
            })
        }
        Err(error) => {
            let error = target_error(error);
            out.push(Check::detail(
                CheckCode::TargetVersion,
                CheckStatus::Error,
                format!("cannot read the Stalwart version and permissions: {error}").into(),
            ));
            Ok(Target::Failed(error))
        }
    }
}

fn target_error(error: StalwartError) -> Error {
    match error {
        StalwartError::Transport(JmapError::Auth(text)) => {
            Error::Account(format!("authentication rejected: {text}"))
        }
        error => stalwart_error(error),
    }
}

#[derive(Clone, Copy)]
pub(super) enum AllowIp {
    Managed,
    Untouched,
}

impl AllowIp {
    const fn of(planned: bool) -> AllowIp {
        if planned {
            AllowIp::Managed
        } else {
            AllowIp::Untouched
        }
    }

    const fn required(self) -> &'static [Need] {
        match self {
            AllowIp::Managed => &[Need::Provision, Need::AllowIp],
            AllowIp::Untouched => &[Need::Provision],
        }
    }
}

pub(super) fn verdicts(info: &TargetInfo, allow_ip: AllowIp, out: &mut Vec<Check>) {
    out.push(match info.version {
        TargetVersion::V1_2Plus => Check::detail(
            CheckCode::TargetVersion,
            CheckStatus::Ok,
            format!("Stalwart 1.2 or later, {} edition", edition(info.edition)).into(),
        ),
        TargetVersion::Pre1_2 => {
            Check::detail(CheckCode::TargetVersion, CheckStatus::Error, PRE_1_2.into())
        }
    });
    out.push(permissions(info, allow_ip));
    let superuser = if info.permissions.is_superuser() {
        "the admin account is a superuser, so the upload and request size limits listed under Stalwart limits do not apply to it"
    } else {
        "the admin account is not a superuser, so the upload and request size limits listed under Stalwart limits apply to it"
    };
    out.push(Check::detail(
        CheckCode::TargetSuperuser,
        CheckStatus::Ok,
        superuser.into(),
    ));
    let limits = &info.limits;
    let mut detail = String::with_capacity(320);
    detail.push_str("uploads up to ");
    let _ = write_bytes(limits.max_size_upload, &mut detail);
    detail.push_str(", requests up to ");
    let _ = write_bytes(limits.max_size_request, &mut detail);
    let _ = write!(
        detail,
        ", {} objects per set and {} per get, {} calls per request, \
         {} concurrent requests and {} concurrent uploads",
        limits.max_objects_in_set,
        limits.max_objects_in_get,
        limits.max_calls_in_request,
        limits.max_concurrent_requests,
        limits.max_concurrent_upload,
    );
    let _ = match info.redirects {
        Some(redirects) => write!(
            detail,
            "; forwarding rules redirect a message to at most {redirects} {} \
             (a server setting the administrator can raise)",
            address_noun(redirects)
        ),
        None => {
            let redirects = RuleCaps::default().redirects;
            write!(
                detail,
                "; the forwarding limit could not be read, so at most {redirects} {} per message is assumed",
                address_noun(redirects)
            )
        }
    };
    out.push(Check::detail(
        CheckCode::TargetLimits,
        CheckStatus::Ok,
        detail.into(),
    ));
}

const fn address_noun(count: usize) -> &'static str {
    if count == 1 { "address" } else { "addresses" }
}

fn permissions(info: &TargetInfo, allow_ip: AllowIp) -> Check {
    let missing = info.permissions.missing(allow_ip.required());
    if missing.is_empty() {
        return Check::detail(
            CheckCode::TargetPermissions,
            CheckStatus::Ok,
            "every required permission is held".into(),
        );
    }
    let mut detail = String::from("missing permissions: ");
    for (index, requirement) in missing.iter().enumerate() {
        if index > 0 {
            detail.push_str(", ");
        }
        for (alternative, name) in requirement.iter().enumerate() {
            if alternative > 0 {
                detail.push_str(" or ");
            }
            detail.push_str(name);
        }
    }
    Check::detail(
        CheckCode::TargetPermissions,
        CheckStatus::Error,
        detail.into(),
    )
}

fn edition(edition: Edition) -> &'static str {
    match edition {
        Edition::Oss => "open source",
        Edition::Community => "community",
        Edition::Enterprise => "enterprise",
        Edition::Unknown => "unknown",
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/target/tests.rs"]
mod tests;
