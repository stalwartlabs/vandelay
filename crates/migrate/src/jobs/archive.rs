/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::mem;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use regex::Regex;
use rusqlite::OptionalExtension;
use time::OffsetDateTime;
use vandelay_connect::model::{AccountAccess, Configured, Loss, PasswordSource, Principal};
use vandelay_engine::archive::Archive;
use vandelay_engine::archive::sources::SourceKind;
use vandelay_engine::error::Error;
use vandelay_engine::failpoint;
use vandelay_engine::import::Import;
use vandelay_engine::import::google::Surfaces as GoogleSurfaces;
use vandelay_engine::import::imap::FolderScope;
use vandelay_engine::logging::Logger;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::sync::{RunMode, RunOutcome, Summary};
use vandelay_engine::types::ObjectType;
use vandelay_stalwart::provision::desired::EmailAddress;

use super::settings::{SieveImport, import_settings};
use super::{
    AccountId, AttemptSummary, CopyPhase, CopySummary, JobEvent, Server, SignedIn, TaskOutcome,
};
use crate::plan::DataPlan;
use crate::project::ProjectError;
use crate::runner::JobCtx;
use crate::scheduler::PrincipalExtras;

const REREAD_AFTER: Duration = Duration::from_secs(3600);
const JUNK_ROLE: &str = "junk";
const TRASH_ROLE: &str = "trash";
const SOURCE_PRINCIPAL: &str = "SELECT p.address, p.kind, p.extras, p.disabled FROM accounts c \
     JOIN principals p ON p.id = c.principal WHERE c.id = ?1";
const LAST_IMPORT: &str = "UPDATE accounts SET last_import_at = ?2 WHERE id = ?1";

pub(super) fn archive(ctx: &JobCtx) -> TaskOutcome {
    let outcome = match import_source(ctx) {
        Ok(Imported { run, signed_in }) => {
            let import = CopyPhase::from(&run.summary);
            TaskOutcome::new(run)
                .with_summary(AttemptSummary::Copy(CopySummary {
                    import: Some(import),
                    export: None,
                }))
                .with_signed_in(signed_in)
        }
        Err(error) => TaskOutcome::new(RunOutcome::failed(error)),
    }
    .with_meter(ctx.metered());
    let refused = Server::Source.refusing(outcome.run.error.as_ref());
    if outcome.run.error.is_some() {
        return outcome.with_refused(refused);
    }
    outcome.with_event(JobEvent::Archived)
}

pub(super) struct Imported {
    pub(super) run: RunOutcome,
    pub(super) signed_in: SignedIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ImportMark {
    ResetAtStart,
    ResetOnChange,
}

pub(super) fn import_source(ctx: &JobCtx) -> Result<Imported, Error> {
    import_source_with(ctx, ImportMark::ResetAtStart)
}

pub(super) fn import_source_with(ctx: &JobCtx, mark: ImportMark) -> Result<Imported, Error> {
    let id = ctx
        .account
        .ok_or_else(|| Error::Usage("an archive task needs an account".into()))?;
    if mark == ImportMark::ResetAtStart {
        ctx.last_import(id, None)?;
    }
    let principal = ctx.source_principal(id)?;
    let read_at = Instant::now();
    let (access, tls) =
        ctx.with_source(|connector, cx| Ok((connector.access(&principal, cx)?, cx.tls.clone())))?;
    ctx.record_losses(id, access.losses)?;
    let plan = &ctx.plan.data.folders;
    let own = ctx
        .plan
        .accounts
        .iter()
        .find(|entry| entry.address == principal.address)
        .map(|entry| &entry.folders);
    let include = own
        .map(|folders| &folders.include)
        .filter(|list| !list.is_empty())
        .unwrap_or(&plan.include);
    let exclude = own
        .map(|folders| &folders.exclude)
        .filter(|list| !list.is_empty())
        .unwrap_or(&plan.exclude);
    let include = folder_regexes(include)?;
    let exclude = folder_regexes(exclude)?;
    let mut imports = access.imports;
    imports.retain_mut(|configured| ctx.plan.data.select_surfaces(&mut configured.import));
    ctx.plan
        .data
        .narrow_folders(&mut imports, &include, &exclude);
    let archive = ctx.archive(id)?;
    let signed_in = SignedIn {
        source: !imports.is_empty(),
        target: false,
    };
    let sieve = SieveImport::of(&imports);
    let (dav, others): (Vec<Configured>, Vec<Configured>) = imports.into_iter().partition(is_dav);
    let mut run = run_imports(ctx, others, &tls, &archive, RunMode::Apply);
    if run.error.is_none() && !dav.is_empty() {
        let dav = ctx.cancel.check().and_then(|()| {
            dav_units(
                read_at.elapsed(),
                dav,
                || ctx.fresh_access(&principal),
                |losses| ctx.record_losses(id, losses),
            )
        });
        match dav {
            Ok(dav) => {
                let rest = run_imports(ctx, dav, &tls, &archive, RunMode::Apply);
                run.summary.absorb(rest.summary);
                run.error = rest.error;
            }
            Err(error) => run.error = Some(error),
        }
    }
    let mut run = with_settings(ctx, id, &principal, &archive, RunMode::Apply, sieve, run);
    let mut losses: Vec<Loss> = mem::take(&mut run.summary.not_copied)
        .into_iter()
        .map(Loss::not_copied)
        .collect();
    if contacts_written(&run.summary) {
        uri_less_losses(
            &ctx.logger(),
            &archive,
            principal.address.as_str(),
            &mut losses,
        );
    }
    ctx.record_losses(id, losses)?;
    match mark.after(&run) {
        MarkAfter::Set => ctx.last_import(id, Some(OffsetDateTime::now_utc().unix_timestamp()))?,
        MarkAfter::Clear => ctx.last_import(id, None)?,
        MarkAfter::Keep => {}
    }
    if run.error.is_none() {
        failpoint!(ctx.failpoints, "archive.after_import");
    }
    Ok(Imported { run, signed_in })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkAfter {
    Set,
    Clear,
    Keep,
}

impl ImportMark {
    fn after(self, run: &RunOutcome) -> MarkAfter {
        if run.error.is_none() && !run.summary.any_failed() {
            MarkAfter::Set
        } else if self == ImportMark::ResetOnChange && changed(&run.summary) {
            MarkAfter::Clear
        } else {
            MarkAfter::Keep
        }
    }
}

fn contacts_written(summary: &Summary) -> bool {
    summary
        .get(ObjectType::ContactCard)
        .is_some_and(|counts| counts.created > 0 || counts.updated > 0)
}

fn uri_less_losses(logger: &Logger, archive: &Path, address: &str, losses: &mut Vec<Loss>) {
    let scanned = Archive::open_read_only(archive)
        .map_err(Error::from)
        .and_then(|db| Ok(db.store().contact_cards().uri_less_services()?));
    match scanned {
        Ok(services) => losses.extend(services.into_iter().map(|service| {
            Loss::item(format_args!(
                "IM address {} of contact {} is not migrated: Stalwart keeps an online service \
                 only when it has a URI",
                service.user, service.contact
            ))
        })),
        Err(error) => {
            logger.warn(format_args!(
                "IM addresses of the contacts of {address} were not checked: {error}"
            ));
            losses.push(Loss::item(format_args!(
                "IM addresses of the contacts of {address} were not checked; Stalwart drops an \
                 online service that has no URI, so some may not be migrated"
            )));
        }
    }
}

fn changed(summary: &Summary) -> bool {
    summary.per_type.iter().any(|(_, counts)| {
        counts.created > 0 || counts.updated > 0 || counts.deleted > 0 || counts.failed > 0
    })
}

pub(crate) fn import_account(
    ctx: &JobCtx,
    id: AccountId,
    principal: &Principal,
    imports: impl IntoIterator<Item = Configured> + AsRef<[Configured]>,
    tls: &TlsPolicy,
    archive: &Path,
    mode: RunMode,
) -> RunOutcome {
    let sieve = SieveImport::of(imports.as_ref());
    let run = run_imports(ctx, imports, tls, archive, mode);
    with_settings(ctx, id, principal, archive, mode, sieve, run)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reread {
    Yes,
    No,
}

impl Reread {
    fn after(elapsed: Duration) -> Reread {
        if elapsed >= REREAD_AFTER {
            Reread::Yes
        } else {
            Reread::No
        }
    }
}

fn dav_units(
    elapsed: Duration,
    first: Vec<Configured>,
    reread: impl FnOnce() -> Result<AccountAccess, Error>,
    record_losses: impl FnOnce(Vec<Loss>) -> Result<(), Error>,
) -> Result<Vec<Configured>, Error> {
    match Reread::after(elapsed) {
        Reread::No => Ok(first),
        Reread::Yes => {
            let access = reread()?;
            record_losses(access.losses)?;
            Ok(access.imports.into_iter().filter(is_dav).collect())
        }
    }
}

fn is_dav(configured: &Configured) -> bool {
    matches!(configured.import, Import::Dav(_))
}

fn with_settings(
    ctx: &JobCtx,
    id: AccountId,
    principal: &Principal,
    archive: &Path,
    mode: RunMode,
    sieve: SieveImport,
    mut run: RunOutcome,
) -> RunOutcome {
    if run.error.is_some() {
        return run;
    }
    match import_settings(ctx, id, principal, archive, mode, &run.summary, sieve) {
        Ok(Some(settings)) => {
            run.summary.absorb(settings.summary);
            run.error = settings.error;
        }
        Ok(None) => {}
        Err(error) => run.error = Some(error),
    }
    run
}

fn run_imports(
    ctx: &JobCtx,
    imports: impl IntoIterator<Item = Configured>,
    tls: &TlsPolicy,
    archive: &Path,
    mode: RunMode,
) -> RunOutcome {
    let mut summary = Summary::default();
    for mut configured in imports {
        if let Err(error) = ctx.cancel.check() {
            return RunOutcome {
                summary,
                error: Some(error),
            };
        }
        if let Err(error) = kind_unchanged(archive, &configured.import) {
            return RunOutcome {
                summary,
                error: Some(error),
            };
        }
        let mut options = ctx.run_options(archive.to_path_buf(), &configured.budgets);
        options.tls.clone_from(tls);
        options.mode = mode;
        if let Import::Imap(import) = &mut configured.import {
            import.imap_connections = import.imap_connections.min(options.threads);
        }
        let run = configured.import.run(options);
        summary.absorb(run.summary);
        if let Some(error) = run.error {
            return RunOutcome {
                summary,
                error: Some(error),
            };
        }
    }
    RunOutcome {
        summary,
        error: None,
    }
}

fn mail_kind(import: &Import) -> Option<SourceKind> {
    match import {
        Import::Imap(_) => Some(SourceKind::Imap),
        Import::Gmail(_) => Some(SourceKind::Gmail),
        Import::Zimbra(import) => Some(import.content.kind()),
        Import::Jmap(_)
        | Import::Dav(_)
        | Import::LocalDav(_)
        | Import::ManageSieve(_)
        | Import::Maildir(_)
        | Import::Takeout(_)
        | Import::Ews(_)
        | Import::Graph(_)
        | Import::Google(_)
        | Import::Settings(_) => None,
    }
}

fn kind_unchanged(archive: &Path, import: &Import) -> Result<(), Error> {
    let Some(kind) = mail_kind(import) else {
        return Ok(());
    };
    if kind.rivals().is_empty() || !archive.exists() {
        return Ok(());
    }
    let db = Archive::open_read_only(archive)?;
    let sources = db.store().sources();
    for &rival in kind.rivals() {
        if sources.recorded(rival)?.is_some() {
            return Err(Error::SourceChange(format!(
                "this account's mail would now be read through {} but its archive was made through {}, \
                 and the two cannot share an archive without copying its mail twice; this happens when \
                 the source setting that decides how its mail is read changed after it was first \
                 archived (on Zimbra, the account's status or its IMAP access). Put the source back \
                 as it was and retry, or choose Re-run from scratch (before the switch) to archive it again",
                kind.label(),
                rival.label()
            )));
        }
    }
    Ok(())
}

impl DataPlan {
    fn select_surfaces(&self, import: &mut Import) -> bool {
        match import {
            Import::Graph(import) => {
                let surfaces = &mut import.surfaces;
                surfaces.mail &= self.selects(ObjectType::Mailbox);
                surfaces.calendar &= self.calendars;
                surfaces.contacts &= self.contacts;
                surfaces.files &= self.files;
                surfaces.mail || surfaces.calendar || surfaces.contacts || surfaces.files
            }
            Import::Google(import) => {
                let calendars = import.surfaces.calendars() && self.calendars;
                let contacts = import.surfaces.contacts() && self.contacts;
                import.surfaces = match (calendars, contacts) {
                    (true, true) => GoogleSurfaces::Both,
                    (true, false) => GoogleSurfaces::Calendars,
                    (false, true) => GoogleSurfaces::Contacts,
                    (false, false) => return false,
                };
                true
            }
            Import::Imap(_)
            | Import::Maildir(_)
            | Import::Gmail(_)
            | Import::Zimbra(_)
            | Import::Jmap(_)
            | Import::Dav(_)
            | Import::LocalDav(_)
            | Import::ManageSieve(_)
            | Import::Takeout(_)
            | Import::Ews(_)
            | Import::Settings(_) => true,
        }
    }

    fn narrow_folders(&self, imports: &mut [Configured], include: &[Regex], exclude: &[Regex]) {
        for configured in imports {
            let (folders, excluded) = match &mut configured.import {
                Import::Imap(import) => {
                    self.exclude_special(&mut import.exclude_special);
                    if self.subscribed_only {
                        import.scope = FolderScope::Subscribed;
                    }
                    (&mut import.include, &mut import.exclude)
                }
                Import::Maildir(import) => (&mut import.include, &mut import.exclude),
                Import::Gmail(import) => {
                    self.exclude_special(&mut import.exclude_special);
                    (&mut import.include, &mut import.exclude)
                }
                Import::Zimbra(import) => {
                    self.exclude_special(&mut import.exclude_special);
                    (&mut import.include, &mut import.exclude)
                }
                Import::Jmap(_)
                | Import::Dav(_)
                | Import::LocalDav(_)
                | Import::ManageSieve(_)
                | Import::Takeout(_)
                | Import::Ews(_)
                | Import::Graph(_)
                | Import::Google(_)
                | Import::Settings(_) => continue,
            };
            folders.clear();
            folders.extend_from_slice(include);
            excluded.extend_from_slice(exclude);
        }
    }

    fn exclude_special(&self, roles: &mut Vec<String>) {
        if self.skip_junk {
            roles.push(JUNK_ROLE.to_owned());
        }
        if self.skip_trash {
            roles.push(TRASH_ROLE.to_owned());
        }
    }
}

fn folder_regexes(patterns: &[Box<str>]) -> Result<Vec<Regex>, Error> {
    patterns
        .iter()
        .map(|pattern| {
            Regex::new(pattern)
                .map_err(|error| Error::Usage(format!("folder filter {pattern:?}: {error}")))
        })
        .collect()
}

impl JobCtx {
    pub(super) fn metered(&self) -> u64 {
        self.meter()
            .map_or(0, |meter| meter.bytes.load(Ordering::Relaxed))
    }

    pub(crate) fn source_principal(&self, id: AccountId) -> Result<Principal, Error> {
        let (address, code, extras, disabled) = self
            .state
            .write(move |tx| {
                tx.prepare_cached(SOURCE_PRINCIPAL)?
                    .query_row([id.get()], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, bool>(3)?,
                        ))
                    })
                    .optional()
                    .map_err(ProjectError::from)
            })?
            .ok_or_else(|| id.not_in_state())?;
        let address = EmailAddress::parse(&address)
            .map_err(|_| Error::Usage(format!("{address:?} is not a valid source address")))?;
        let kind = serde_json::from_str::<PrincipalExtras>(&extras)
            .map_err(|_| ProjectError::StateMalformed {
                what: "principals.extras",
            })
            .and_then(|extras| extras.account_kind(&code))?;
        Ok(Principal {
            kind,
            address,
            target: None,
            display: None,
            aliases: Default::default(),
            login_forms: Default::default(),
            size: None,
            items: None,
            quota: None,
            disabled,
            password: PasswordSource::None,
        })
    }

    fn last_import(&self, id: AccountId, at: Option<i64>) -> Result<(), Error> {
        self.state
            .write(move |tx| {
                tx.prepare_cached(LAST_IMPORT)?.execute((id.get(), at))?;
                Ok(())
            })
            .map_err(Error::from)
    }

    fn fresh_access(&self, principal: &Principal) -> Result<AccountAccess, Error> {
        self.with_source(|connector, cx| connector.access(principal, cx))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/archive/tests.rs"]
mod tests;
