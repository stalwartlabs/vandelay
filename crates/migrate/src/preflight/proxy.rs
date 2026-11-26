/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::time::Duration;

use rusqlite::Transaction;
use vandelay_connect::detect::greeting::{self, Dial};
use vandelay_connect::detect::{Evidence, ProbeError};
use vandelay_engine::error::Error;
use vandelay_engine::logging::Logger;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::net::stream::{ConnectMode, Connector, Timeouts};
use vandelay_engine::sync::cancel::Cancel;

use super::report::{Check, CheckCode, CheckStatus};
use super::write;
use crate::jobs::CutoverMode;
use crate::plan::{Internal, PlanIssue, ProxyPlan};
use crate::project::ProjectError;
use crate::project::id::ProjectId;
use crate::proxy::{Destination, EndpointTls, ProxyAdmin, ProxyError, Unmapped};
use crate::runner::JobCtx;
use crate::text::ExactText;

const PROJECT_ID: &str = "SELECT project_id FROM meta WHERE id = 1";
const SENTINEL_PREFIX: &str = "vandelay-preflight-sentinel-";
const SENTINEL_DOMAIN: &str = "@vandelay.invalid";
const SOURCE_PROTOCOL: &str = "imap";
const REACH_TIMEOUT: Duration = Duration::from_secs(10);
const GREETING_DEADLINE: Duration = Duration::from_secs(20);
const IMAPS_PORT: u16 = 993;
const NOT_PROXIED: &str = "the cutover is not in proxy mode, so there is no proxy to test";

struct Sentinel(Box<str>);

enum Store {
    Writable,
    ReadOnly,
    NotKept,
    Failed { error: ProxyError, left: bool },
}

impl Sentinel {
    fn read(tx: &Transaction<'_>) -> Result<Sentinel, ProjectError> {
        let id: String = tx
            .prepare_cached(PROJECT_ID)?
            .query_row([], |row| row.get(0))?;
        let id =
            ProjectId::parse(&id).ok_or(ProjectError::StateMalformed { what: "project_id" })?;
        Ok(Sentinel::of(&id))
    }

    fn of(id: &ProjectId) -> Sentinel {
        let id = id.as_str();
        let mut name =
            String::with_capacity(SENTINEL_PREFIX.len() + id.len() + SENTINEL_DOMAIN.len());
        name.push_str(SENTINEL_PREFIX);
        name.push_str(id);
        name.push_str(SENTINEL_DOMAIN);
        Sentinel(name.into_boxed_str())
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

pub(super) fn test(ctx: &JobCtx, out: &mut Vec<Check>) -> Result<Option<Error>, Error> {
    if ctx.plan.cutover.mode != CutoverMode::Proxy {
        out.push(check_of(CheckStatus::Ok, NOT_PROXIED.into()));
        return Ok(None);
    }
    check(ctx, out)
}

pub(super) fn check(ctx: &JobCtx, out: &mut Vec<Check>) -> Result<Option<Error>, Error> {
    if ctx.plan.cutover.mode != CutoverMode::Proxy {
        return Ok(None);
    }
    let plan = match ctx
        .plan
        .cutover_proxy()
        .and_then(|plan| plan.ok_or(PlanIssue::ProxyModeWithoutProxy))
    {
        Ok(plan) => plan,
        Err(issue) => {
            out.push(check_of(CheckStatus::Error, ExactText::boxed(&issue)));
            return Ok(None);
        }
    };
    let admin = match ctx.proxy_admin(plan) {
        Ok(admin) => admin,
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(error) => {
            out.push(check_of(CheckStatus::Error, ExactText::boxed(&error)));
            return Ok(Some(error));
        }
    };
    let sentinel = write(ctx, Sentinel::read)?;
    let source_protocol = ctx
        .plan
        .source()
        .is_ok_and(|source| source.reads_mail_over_imap())
        .then_some(SOURCE_PROTOCOL);
    let (check, failed) = probe(
        &admin,
        plan,
        &sentinel,
        source_protocol,
        &ctx.cancel,
        &ctx.logger(),
    );
    ctx.cancel.check()?;
    out.push(check);
    Ok(failed)
}

fn probe(
    admin: &ProxyAdmin,
    plan: &ProxyPlan,
    sentinel: &Sentinel,
    source_protocol: Option<&str>,
    cancel: &Cancel,
    logger: &Logger,
) -> (Check, Option<Error>) {
    let failed = |stage: &str, error: ProxyError| {
        let check = check_of(CheckStatus::Error, format!("{stage}: {error}").into());
        (check, Some(Error::from(error)))
    };
    if let Err(error) = admin.health() {
        return failed("proxy admin API health check failed", error);
    }
    let destinations = match admin.destinations() {
        Ok(destinations) => destinations,
        Err(error) => return failed("cannot list the proxy destinations", error),
    };
    let mut detail = String::new();
    let old = destination(&destinations, &plan.old_destination, "old", &mut detail);
    destination(&destinations, &plan.new_destination, "new", &mut detail);
    let store = old.map(|_| store(admin, sentinel, &plan.old_destination));
    let mut failure = None;
    match store {
        None => push(
            &mut detail,
            "the mapping store was not tested: it needs the old destination",
        ),
        Some(Store::Writable) => {}
        Some(Store::ReadOnly) => push(
            &mut detail,
            "the proxy mapping store is read-only: proxy mode needs a writable store (a file, Redis or SQL store without read_only)",
        ),
        Some(Store::NotKept) => push(
            &mut detail,
            "the proxy accepted a test mapping but did not keep it: proxy mode needs a store that keeps mappings",
        ),
        Some(Store::Failed { error, left }) => {
            let _ = write!(
                separated(&mut detail),
                "the mapping store write test failed: {error}"
            );
            if left {
                let url = admin.mapping_url(sentinel.as_str());
                let _ = write!(
                    detail,
                    "; the test mapping {} may remain in the store: running pre-flight again removes it, or remove it with DELETE {url}",
                    sentinel.as_str()
                );
                logger.warn(format_args!(
                    "the proxy test mapping {} may remain in the store; running pre-flight again removes it, or remove it with DELETE {url}",
                    sentinel.as_str()
                ));
            }
            failure = Some(Error::from(error));
        }
    }
    if !detail.is_empty() {
        return (check_of(CheckStatus::Error, detail.into()), failure);
    }
    let _ = write!(
        detail,
        "proxy admin API at {} answers; destinations {} (old) and {} (new) are up; the mapping store is writable",
        plan.admin_url, plan.old_destination, plan.new_destination
    );
    let Some(protocol) = source_protocol else {
        return (check_of(CheckStatus::Ok, detail.into()), None);
    };
    let status = match plan.internal_source(protocol, &destinations) {
        None => {
            let _ = write!(
                detail,
                "; the source's internal address is unknown: set proxy.source_internal or give the proxy destination {} an {protocol} endpoint, because vandelay must reach the source directly and never through the proxy",
                plan.old_destination
            );
            CheckStatus::Warn
        }
        Some(internal) => {
            let mode = connect_mode(&internal);
            match answer(&internal, mode, cancel, logger) {
                Ok(Answer::Source) => {
                    let _ = write!(
                        detail,
                        "; the source answers IMAP at its internal address {}",
                        internal.address
                    );
                    CheckStatus::Ok
                }
                Ok(Answer::Proxy(evidence)) => {
                    let _ = write!(
                        detail,
                        "; the internal address {} answers as the migration proxy ({}), not as the source: set proxy.source_internal to the source's own IMAP address or fix the imap endpoint of the proxy destination {}, because vandelay must reach the source directly and never through the proxy",
                        internal.address, evidence.detail, plan.old_destination
                    );
                    CheckStatus::Warn
                }
                Err(error) => {
                    let _ = write!(
                        detail,
                        "; the source cannot be reached at its internal address {}: {error}",
                        internal.address
                    );
                    if let (ConnectMode::ImplicitTls, Some(name)) = (mode, &internal.server_name) {
                        let _ = write!(
                            detail,
                            "; the certificate is checked against {} and not against the server name {name}, so a certificate issued only for {name} also fails this check",
                            internal.address.host()
                        );
                    }
                    CheckStatus::Warn
                }
            }
        }
    };
    (check_of(status, detail.into()), None)
}

enum Answer {
    Source,
    Proxy(Evidence),
}

fn connect_mode(internal: &Internal) -> ConnectMode {
    match internal.tls {
        Some(EndpointTls::Implicit) => ConnectMode::ImplicitTls,
        None if internal.address.port() == IMAPS_PORT => ConnectMode::ImplicitTls,
        _ => ConnectMode::Plain,
    }
}

fn answer(
    internal: &Internal,
    mode: ConnectMode,
    cancel: &Cancel,
    logger: &Logger,
) -> Result<Answer, Box<str>> {
    let address = &internal.address;
    let connector = Connector::new(&TlsPolicy::Verify)
        .map_err(|error| ExactText::boxed(&error))?
        .with_timeouts(Timeouts {
            connect: REACH_TIMEOUT,
            io: REACH_TIMEOUT,
        });
    let host: Box<str> = address.host().into();
    let port = address.port();
    let logger = logger.clone();
    let found = greeting::bounded(&address.to_string(), cancel, GREETING_DEADLINE, move || {
        Dial {
            connector: &connector,
            host: &host,
            port,
            mode,
            logger,
        }
        .imap()
    });
    match found {
        Ok(found) => Ok(Evidence::migration_proxy(found.id, found.jmap_access)
            .map_or(Answer::Source, Answer::Proxy)),
        Err(ProbeError::Transport { error, .. }) => Err(error),
        Err(error) => Err(ExactText::boxed(&error)),
    }
}

fn destination<'d>(
    destinations: &'d [Destination],
    name: &str,
    role: &str,
    detail: &mut String,
) -> Option<&'d Destination> {
    let Some(found) = destinations
        .iter()
        .find(|destination| *destination.destination == *name)
    else {
        let _ = write!(
            separated(detail),
            "the proxy does not know the {role} destination {name}"
        );
        return None;
    };
    if !found.is_up() {
        let _ = write!(
            separated(detail),
            "the {role} destination {name} is down ({} consecutive failures)",
            found.health.consecutive_failures
        );
    }
    Some(found)
}

fn store(admin: &ProxyAdmin, sentinel: &Sentinel, destination: &str) -> Store {
    let name = sentinel.as_str();
    match admin.map(name, destination) {
        Ok(()) => match admin.unmap(name) {
            Ok(Unmapped::Removed) => Store::Writable,
            Ok(Unmapped::Absent) => Store::NotKept,
            Err(error) => Store::Failed { error, left: true },
        },
        Err(ProxyError::ReadOnlyStore) => Store::ReadOnly,
        Err(
            error @ (ProxyError::Unauthorized
            | ProxyError::LockedOut { .. }
            | ProxyError::UnknownDestination
            | ProxyError::Status { .. }),
        ) => Store::Failed { error, left: false },
        Err(error) => {
            let _ = admin.unmap(name);
            Store::Failed { error, left: true }
        }
    }
}

fn separated(detail: &mut String) -> &mut String {
    if !detail.is_empty() {
        detail.push_str("; ");
    }
    detail
}

fn push(detail: &mut String, text: &str) {
    separated(detail).push_str(text);
}

fn check_of(status: CheckStatus, detail: Box<str>) -> Check {
    Check::detail(CheckCode::Proxy, status, detail)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/proxy/tests.rs"]
mod tests;
