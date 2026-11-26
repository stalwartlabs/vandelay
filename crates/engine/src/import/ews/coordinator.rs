/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use url::Url;

use crate::archive::ids::ews::EwsIds;
use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId, Store};
use crate::error::Error;
use crate::exchange::ews::EwsClient;
use crate::exchange::ews::autodiscover::{Autodiscover, DiscoveryResult, DiscoverySource};
use crate::exchange::ews::client::EwsCredential;
use crate::exchange::ews::types::MailboxKind;
use crate::logging::{Logger, Phase};
use crate::net::http::{ClientOptions, LoggedUrl, RetryStats};
use crate::net::token::TokenIdentity;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::vanish::{Children, OnRowError, VanishedSweep};
use crate::sync::{RunOptions, RunOutcome, Summary, TypeCounts};
use crate::types::ObjectType;

use super::auth::{EwsAccess, EwsAuth, SignedIn};
use super::folder_sync::ItemKind;
use super::folders::FolderPlan;
use super::items::{ItemEnumeration, ItemRunCtx, SyncBatch};

const LABELS: [ObjectType; 6] = [
    ObjectType::Mailbox,
    ObjectType::Calendar,
    ObjectType::AddressBook,
    ObjectType::Email,
    ObjectType::CalendarEvent,
    ObjectType::ContactCard,
];
const DRY_RUN_LABELS: [ObjectType; 3] = [
    ObjectType::Mailbox,
    ObjectType::Calendar,
    ObjectType::AddressBook,
];
const DEFAULT_PATH: &str = "/EWS/Exchange.asmx";
const ENDPOINT: &str = "Exchange.asmx";
const EWS_SEGMENT: &str = "EWS";

#[derive(Debug)]
pub struct EwsImport {
    pub url: Option<String>,
    pub access: EwsAccess,
    pub mailbox_kind: MailboxKind,
    pub auth: EwsAuth,
    pub ews_connections: usize,
    pub getitem_batch: usize,
    pub attachment_batch: usize,
    pub enumeration: ItemEnumeration,
    pub source_change: SourceChange,
}

pub struct EwsCoordinator<'a> {
    pub store: Store<'a>,
    pub source: SourceId,
    pub items: ItemRunCtx<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionUrl(String);

#[derive(Default)]
struct EwsCounts([TypeCounts; LABELS.len()]);

struct Session {
    credential: EwsCredential,
    identity: TokenIdentity,
    mailbox: String,
    url: SessionUrl,
}

impl<'a> EwsCoordinator<'a> {
    pub fn ids(&self) -> EwsIds<'a> {
        self.store.ews_ids(self.source)
    }

    pub fn ids_in<'s>(&self, store: Store<'s>) -> EwsIds<'s> {
        store.ews_ids(self.source)
    }

    pub fn sweep<K: AsRef<str>>(
        &self,
        ty: ObjectType,
        vanished: &[(K, LocalId)],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        TypeCounts::committed(counts, |swept| {
            VanishedSweep::new(self.store, OnRowError::Count, Children::Restrict).run(
                ty,
                vanished,
                swept,
                |store, item_id, _| self.ids_in(store).delete(ty, item_id.as_ref()),
                |_, _, _| {},
            )
        })
        .map_err(Error::partial)
    }

    pub fn sweep_covered<K: AsRef<str>>(
        &self,
        ty: ObjectType,
        vanished: &[(K, LocalId)],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        TypeCounts::committed(counts, |swept| {
            VanishedSweep::new(self.store, OnRowError::Count, Children::Restrict).run(
                ty,
                vanished,
                swept,
                |store, item_id, _| self.ids_in(store).delete(ty, item_id.as_ref()),
                |_, _, _| {},
            )
        })
        .map_err(Error::partial)
    }
}

impl EwsCounts {
    fn split(&mut self, kind: ItemKind) -> (&mut TypeCounts, &mut TypeCounts) {
        let [mailbox, calendar, addressbook, email, event, contact] = &mut self.0;
        match kind {
            ItemKind::Message => (mailbox, email),
            ItemKind::Contact => (addressbook, contact),
            ItemKind::Event => (calendar, event),
        }
    }

    fn store_into(self, logger: &Logger, summary: &mut Summary) {
        for (label, counts) in LABELS.into_iter().zip(self.0) {
            summary.record(logger, label, counts);
        }
    }
}

impl SessionUrl {
    pub fn explicit(raw: &str) -> Result<SessionUrl, Error> {
        let parsed = Url::parse(raw).map_err(|e| {
            Error::Usage(format!(
                "invalid --url {:?}: {e}",
                LoggedUrl(raw).to_string()
            ))
        })?;
        let refused = if parsed.scheme() != "https" {
            Some("must be https://")
        } else if !parsed.username().is_empty() || parsed.password().is_some() {
            Some("must not carry user info")
        } else if parsed.query().is_some() || parsed.fragment().is_some() {
            Some("must not carry a query or fragment")
        } else {
            None
        };
        match refused {
            Some(reason) => Err(Error::Usage(format!("--url {} {reason}", LoggedUrl(raw)))),
            None => Ok(SessionUrl::of(&parsed)),
        }
    }

    pub fn normalise(raw: &str) -> SessionUrl {
        match Url::parse(raw) {
            Ok(parsed) => SessionUrl::of(&parsed),
            Err(_) => SessionUrl(raw.to_owned()),
        }
    }

    fn of(parsed: &Url) -> SessionUrl {
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        let mut out = String::with_capacity(parsed.as_str().len());
        let _ = write!(out, "{}://{host}", parsed.scheme());
        if let Some(port) = parsed.port() {
            let _ = write!(out, ":{port}");
        }
        let path = parsed.path();
        match path.rsplit_once('/') {
            None | Some(("", "")) => out.push_str(DEFAULT_PATH),
            Some((dir, last)) if last.eq_ignore_ascii_case(ENDPOINT) => {
                match dir.rsplit_once('/') {
                    Some((head, segment)) if segment.eq_ignore_ascii_case(EWS_SEGMENT) => {
                        let _ = write!(out, "{head}/{EWS_SEGMENT}/{ENDPOINT}");
                    }
                    _ => {
                        let _ = write!(out, "{dir}/{ENDPOINT}");
                    }
                }
            }
            Some(_) => out.push_str(path),
        }
        SessionUrl(out)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Session {
    fn username<'s>(&'s self, auth: &'s EwsAuth) -> &'s str {
        auth.basic_user()
            .or(self.identity.upn.as_deref())
            .unwrap_or(&self.mailbox)
    }
}

impl EwsImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let prepared = Archive::open(&options.archive)
            .map_err(Error::from)
            .and_then(|archive| self.connect(&options).map(|session| (archive, session)));
        match prepared {
            Ok((archive, session)) => self.run_session(archive, session, options),
            Err(error) => RunOutcome::failed(error),
        }
    }

    fn run_session(&self, archive: Archive, session: Session, options: RunOptions) -> RunOutcome {
        let logger = &options.logger.clone();
        let account_id = self.mailbox_kind.account_id(&session.mailbox).to_string();
        let key = SourceKey {
            kind: SourceKind::ExchangeEws,
            url: session.url.as_str(),
            account_id: &account_id,
        };
        let label = SourceLabel {
            name: session.identity.name.as_deref(),
            username: session.username(&self.auth),
        };
        let client_options = options.client_options();
        let mut run = match ImportRun::start_on(archive, options, &key, label, self.source_change) {
            Ok(run) => run,
            Err(error) => return RunOutcome::failed(error),
        };

        let Session {
            credential,
            mailbox,
            url,
            ..
        } = session;
        let client = EwsClient::new(credential, client_options);
        let owner = (self.mailbox_kind != MailboxKind::PublicFolders).then_some(mailbox.as_str());
        client.set_anchor_mailbox(owner.map(str::to_owned));
        client.set_impersonation(self.access.impersonated().map(str::to_owned));
        let items = ItemRunCtx {
            client: &client,
            url: url.as_str(),
            owner_smtp: owner,
            batch_size: self.getitem_batch.max(1),
            attachment_batch: self.attachment_batch.max(1),
            connections: self.ews_connections,
            enumeration: self.enumeration,
            sync_batch: SyncBatch::MAX,
            options: run.options(),
        };

        let source = match run.claim() {
            SourceClaim::Registered(source) => *source,
            SourceClaim::DryRun(_) => {
                return match self.dry_run(&items) {
                    Ok(found) => {
                        for (ty, found) in DRY_RUN_LABELS.into_iter().zip(found) {
                            run.summary().plan(ty).new = found;
                            let counts = TypeCounts {
                                created: found,
                                ..TypeCounts::default()
                            };
                            run.summary().record(logger, ty, counts);
                        }
                        run.finish(RetryStats::default(), GcFailure::Warn)
                    }
                    Err(error) => run.abort(error, RetryStats::default()),
                };
            }
        };
        let ctx = EwsCoordinator {
            store: run.store(),
            source,
            items,
        };
        let mut counts = EwsCounts::default();
        let result = self.reconcile(&run, &ctx, &mut counts);
        counts.store_into(logger, run.summary());
        let stats = client.stats();
        match result {
            Ok(()) => run.finish(stats, GcFailure::Warn),
            Err(error) => run.abort(error, stats),
        }
    }

    fn reconcile(
        &self,
        run: &ImportRun,
        ctx: &EwsCoordinator<'_>,
        counts: &mut EwsCounts,
    ) -> Result<(), Error> {
        run.checkpoint()?;
        let items = &ctx.items;
        let plan = FolderPlan::discover(
            items.client,
            items.url,
            self.mailbox_kind,
            self.access.target(),
            &items.options.logger,
        )?;
        let logger = &run.options().logger;
        for kind in [ItemKind::Message, ItemKind::Event, ItemKind::Contact] {
            run.checkpoint()?;
            logger.phase(kind.container().into(), Phase::Enumerating);
            let (folders, members) = counts.split(kind);
            ctx.reconcile_folders(kind, &plan, folders, members)?;
        }
        for kind in ItemKind::ALL {
            run.checkpoint()?;
            logger.phase(kind.item().into(), Phase::Fetching);
            logger.progress_start(kind.item().into(), None);
            ctx.reconcile_items(kind, &plan, counts.split(kind).1)?;
        }
        Ok(())
    }

    fn dry_run(&self, items: &ItemRunCtx<'_>) -> Result<[u64; 3], Error> {
        let plan = FolderPlan::discover(
            items.client,
            items.url,
            self.mailbox_kind,
            self.access.target(),
            &items.options.logger,
        )?;
        Ok([plan.mail.len(), plan.calendar.len(), plan.contacts.len()].map(|n| n as u64))
    }

    fn connect(&self, options: &RunOptions) -> Result<Session, Error> {
        self.auth.check_app_access(&self.access)?;
        let explicit = self.url.as_deref().map(SessionUrl::explicit).transpose()?;
        if let Some(url) = &explicit {
            self.auth.check_endpoint(url.as_str())?;
        }
        let SignedIn {
            credential,
            identity,
        } = self.auth.sign_in(&options.client_options())?;
        let (url, source) = match explicit {
            Some(url) => (url, DiscoverySource::SuppliedUrl),
            None => {
                let discovery = self.autodiscover(&identity, options.client_options())?;
                let url = SessionUrl::normalise(&discovery.ews_url);
                self.auth.check_endpoint(url.as_str())?;
                (url, discovery.source)
            }
        };
        options
            .logger
            .progress(format_args!("EWS endpoint {} ({source})", url.as_str()));
        let mailbox = self.resolve_mailbox(&identity)?;
        Ok(Session {
            credential,
            identity,
            mailbox,
            url,
        })
    }

    fn autodiscover(
        &self,
        identity: &TokenIdentity,
        options: ClientOptions,
    ) -> Result<DiscoveryResult, Error> {
        let email = self.access.target().or(identity.upn.as_deref());
        Ok(Autodiscover::new(options).discover(email)?)
    }

    fn resolve_mailbox(&self, identity: &TokenIdentity) -> Result<String, Error> {
        if let Some(mailbox) = self.access.target() {
            return Ok(mailbox.to_owned());
        }
        if let Some(upn) = &identity.upn {
            return Ok(upn.clone());
        }
        if let Some(user) = self.auth.basic_user()
            && user.contains('@')
        {
            return Ok(user.to_owned());
        }
        Err(Error::Account(
            "could not resolve mailbox SMTP; pass --mailbox".to_owned(),
        ))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/ews/coordinator/tests.rs"]
mod tests;
