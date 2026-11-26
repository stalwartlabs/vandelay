/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashSet, VecDeque};
use std::fmt::Write;

use url::Url;

use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, SourceId, Store};
use crate::dav::client::DavClient;
use crate::dav::discover::{
    CollectionListing, DavKind, DavPrincipal, DiscoveredCollection, Discovery, DiscoveryError,
};
use crate::dav::error::DavError;
use crate::dav::href::Href;
use crate::dav::xml::Propfind;
use crate::error::Error;
use crate::logging::{Counted, Grouped, Logger, Phase};
use crate::net::auth::Auth;
use crate::net::http::LoggedUrl;
use crate::sync::run::{GcFailure, ImportRun, SourceLabel};
use crate::sync::{RunMode, RunOptions, RunOutcome, Summary, TypeCounts};
use crate::types::ObjectType;

use super::collections::{CollectionKind, CollectionSync};
use super::items::{ItemOrigin, ItemSync, Server};
use super::replace::Removed;
use super::tree::FileTree;

const BEARER_USERNAME: &str = "(bearer)";

#[derive(Debug, Clone, Copy)]
pub enum DavKindArg {
    Caldav,
    Carddav,
    Webdav,
}

impl DavKindArg {
    pub fn kind(self) -> DavKind {
        match self {
            DavKindArg::Caldav => DavKind::Caldav,
            DavKindArg::Carddav => DavKind::Carddav,
            DavKindArg::Webdav => DavKind::Webdav,
        }
    }

    pub fn source_kind(self) -> SourceKind {
        match self {
            DavKindArg::Caldav => SourceKind::CalDav,
            DavKindArg::Carddav => SourceKind::CardDav,
            DavKindArg::Webdav => SourceKind::WebDav,
        }
    }
}

#[derive(Debug)]
pub struct DavImport {
    pub kind: DavKindArg,
    pub url: String,
    pub auth: Auth,
    pub allow_cleartext: bool,
    pub dav_connections: usize,
    pub multiget_batch: usize,
    pub source_change: SourceChange,
    pub skip: &'static [&'static str],
    pub principal: DavPrincipal,
}

impl DavImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let failed = |error: Error| RunOutcome {
            summary: Summary::default(),
            error: Some(error),
        };
        if let Err(e) = self.check_scheme() {
            return failed(e);
        }
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return failed(e.into()),
        };
        let client = DavClient::new(self.auth.clone(), options.client_options());
        let discovered = match &self.principal {
            DavPrincipal::Discover => Discovery::run(&client, self.kind.kind(), &self.url),
            DavPrincipal::Fixed(principal) => {
                Discovery::fixed(&client, self.kind.kind(), &self.url, principal)
            }
        };
        let mut discovery = match discovered {
            Ok(discovery) => discovery,
            Err(e) => return failed(e.into()),
        };
        for foreign in &discovery.foreign {
            if foreign.mountpoint {
                options.logger.warn(format_args!(
                    "{} is a mountpoint of a collection shared by another account; not imported",
                    foreign.href.as_str()
                ));
            } else {
                options.logger.warn(format_args!(
                    "{} is owned by {}, not by {}; not imported",
                    foreign.href.as_str(),
                    foreign.owner.as_deref().unwrap_or("no reported owner"),
                    LoggedUrl(discovery.principal_url.as_deref().unwrap_or_default())
                ));
            }
        }
        discovery.collections.retain(|collection| {
            !self
                .skip
                .contains(&collection.href.last_component().as_str())
        });
        if let Some(refused) = discovery.refused.take() {
            match archive.store().sources().of_kind(self.kind.source_kind()) {
                Ok(recorded) if recorded.is_empty() => {}
                Ok(_) => return failed(DavError::Refused(refused).into()),
                Err(e) => return failed(e.into()),
            }
        }
        let session_url = SourceIdentity::base_url(&self.url);
        let account_id = SourceIdentity::account_url(
            discovery
                .principal_url
                .as_deref()
                .unwrap_or(&discovery.home_set_url),
        );
        let clean = SourceKey {
            kind: self.kind.source_kind(),
            url: &session_url,
            account_id: &account_id,
        };
        let username = self.username();
        let stored = match SourceIdentity::stored_account(
            archive.store(),
            &clean,
            &username,
            options.mode,
        ) {
            Ok(stored) => stored,
            Err(e) => return failed(e.into()),
        };
        let key = SourceKey {
            account_id: stored.as_deref().unwrap_or(&account_id),
            ..clean
        };
        let label = SourceLabel {
            name: Some(&account_id),
            username: &username,
        };
        let logger = &options.logger.clone();
        let report = || {
            logger.progress(format_args!(
                "Found {} under {} (principal {})",
                Counted::new(
                    discovery.collections.len() as u64,
                    "collection",
                    "collections"
                ),
                LoggedUrl(&discovery.home_set_url),
                LoggedUrl(discovery.principal_url.as_deref().unwrap_or("unknown"))
            ))
        };
        let replace = self.source_change == SourceChange::Replace;
        let mut removed = Removed::default();
        if replace {
            report();
            if options.mode == RunMode::Apply {
                removed = match Removed::other_sources(archive.store(), &key, logger) {
                    Ok(removed) => removed,
                    Err(e) => return failed(e),
                };
            }
        }
        let run = match ImportRun::start_on(archive, options, &key, label, self.source_change) {
            Ok(run) => run,
            Err(e) => return failed(e),
        };
        if !replace {
            report();
        }
        let mut dav = DavRun {
            run,
            client,
            discovery,
            config: self,
        };
        let result = dav.reconcile(&key, removed);
        let stats = dav.client.stats();
        match result {
            Ok(()) => dav.run.finish(stats, GcFailure::WarnAsPartial),
            Err(e) => dav.run.abort(e, stats),
        }
    }

    fn username(&self) -> String {
        match &self.auth {
            Auth::Basic { user, .. } | Auth::Header { user, .. } => user.clone(),
            Auth::Bearer { .. } => BEARER_USERNAME.to_owned(),
        }
    }

    fn check_scheme(&self) -> Result<(), Error> {
        let url = &self.url;
        let parsed = Url::parse(url).map_err(|e| {
            Error::Usage(format!(
                "invalid --url {:?}: {e}",
                LoggedUrl(url).to_string()
            ))
        })?;
        match parsed.scheme() {
            "https" => Ok(()),
            "http" if self.allow_cleartext => Ok(()),
            "http" => Err(Error::Connection(
                "http:// URL requires --allow-cleartext".to_owned(),
            )),
            other => Err(Error::Usage(format!(
                "--url scheme must be http or https, got {other}"
            ))),
        }
    }
}

impl From<DiscoveryError> for Error {
    fn from(err: DiscoveryError) -> Error {
        match err {
            DiscoveryError::NotFound { url } => Error::Usage(format!(
                "no DAV collections found under --url {:?}; \
                 check the URL and that the account has access",
                LoggedUrl(&url).to_string()
            )),
            DiscoveryError::Transport(e) => Error::from(e),
            DiscoveryError::Href(e) => Error::Connection(format!("DAV discovery: bad href: {e}")),
        }
    }
}

struct SourceIdentity;

impl SourceIdentity {
    fn base_url(url: &str) -> String {
        let Ok(parsed) = Url::parse(url) else {
            return url.to_owned();
        };
        let mut base = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or(""));
        if let Some(port) = parsed.port() {
            let _ = write!(base, ":{port}");
        }
        base
    }

    fn account_url(url: &str) -> String {
        let Ok(mut parsed) = Url::parse(url) else {
            return url.to_owned();
        };
        let _ = parsed.set_password(None);
        let _ = parsed.set_username("");
        parsed.set_query(None);
        parsed.set_fragment(None);
        if !parsed.path().ends_with('/') {
            let path = format!("{}/", parsed.path());
            parsed.set_path(&path);
        }
        parsed.into()
    }

    fn stored_account(
        store: Store<'_>,
        key: &SourceKey<'_>,
        username: &str,
        mode: RunMode,
    ) -> rusqlite::Result<Option<String>> {
        let sources = store.sources();
        for other in sources.others(key)? {
            if other.url != key.url
                || other.username != username
                || SourceIdentity::account_url(&other.account_id) != key.account_id
            {
                continue;
            }
            match mode {
                RunMode::Apply => sources.rekey(other.id, key.account_id)?,
                RunMode::DryRun if sources.find(key)?.is_none() => {
                    return Ok(Some(other.account_id));
                }
                RunMode::DryRun => {}
            }
        }
        Ok(None)
    }
}

#[derive(Default)]
pub(super) struct PhaseCounts {
    pub(super) container: TypeCounts,
    pub(super) items: TypeCounts,
}

pub(super) struct PhaseSync<'a> {
    pub(super) run: &'a ImportRun,
    pub(super) source: SourceId,
    pub(super) collections: &'a [DiscoveredCollection],
    pub(super) home: (&'a str, CollectionListing),
    pub(super) origin: ItemOrigin<'a>,
}

impl PhaseSync<'_> {
    pub(super) fn reconcile(
        &self,
        kind: CollectionKind,
        counts: &mut PhaseCounts,
    ) -> Result<(), Error> {
        let options = self.run.options();
        let logger = &options.logger;
        let store = self.run.store();
        let source = self.source;
        let container = kind.container();
        logger.phase(container.into(), Phase::Enumerating);
        let upserted = CollectionSync {
            store,
            source,
            options,
        }
        .reconcile(kind, self.collections, self.home, &mut counts.container)?;
        logger.info(format_args!(
            "{}: {} upserted, {} deleted, {} failed",
            container.label(),
            Grouped(counts.container.created + counts.container.updated),
            Grouped(counts.container.deleted),
            Grouped(counts.container.failed)
        ));
        logger.phase(kind.item().into(), Phase::Fetching);
        logger.progress_start(kind.item().into(), None);
        let items = ItemSync {
            origin: self.origin,
            store,
            source,
            options,
        };
        let collection_failed = |href: &str, e: Error, counts: &mut TypeCounts| {
            if e.aborts_run() {
                return Err(e);
            }
            logger.warn(format_args!(
                "items of {} {href} failed: {e}",
                container.noun()
            ));
            counts.failed += 1;
            Ok(())
        };
        let mut contested = Vec::new();
        for (href, local) in upserted {
            self.run.checkpoint()?;
            match items.reconcile(kind, href.as_str(), local, &mut counts.items) {
                Ok(deferred) => {
                    if !deferred.is_empty() {
                        contested.push((href, local, deferred));
                    }
                }
                Err(e) => collection_failed(href.as_str(), e, &mut counts.items)?,
            }
        }
        for (href, local, deferred) in contested {
            self.run.checkpoint()?;
            if let Err(e) = items.settle(kind, href.as_str(), local, deferred, &mut counts.items) {
                collection_failed(href.as_str(), e, &mut counts.items)?;
            }
        }
        Ok(())
    }
}

struct DavRun {
    run: ImportRun,
    client: DavClient,
    discovery: Discovery,
    config: DavImport,
}

impl DavRun {
    fn logger(&self) -> &Logger {
        &self.run.options().logger
    }

    fn phase(&self) -> Option<CollectionKind> {
        match self.config.kind {
            DavKindArg::Caldav => Some(CollectionKind::Calendar),
            DavKindArg::Carddav => Some(CollectionKind::AddressBook),
            DavKindArg::Webdav => None,
        }
    }

    fn reconcile(&mut self, key: &SourceKey<'_>, removed: Removed) -> Result<(), Error> {
        if self.run.options().mode == RunMode::DryRun {
            if self.config.source_change == SourceChange::Replace {
                let logger = self.logger();
                for other in self.run.store().sources().others(key)? {
                    logger.info(format_args!(
                        "Would remove the {} source {} (account {})",
                        key.kind.label(),
                        other.url,
                        LoggedUrl(&other.account_id)
                    ));
                }
            }
            let result = self.dry_run();
            let logger = self.logger().clone();
            self.run.summary().report_all(&logger);
            return result;
        }
        self.run.checkpoint()?;
        let result = match self.phase() {
            Some(phase) => self.collections(phase),
            None => self.files(),
        };
        removed.add_to(self.run.summary());
        let logger = self.logger().clone();
        self.run.summary().report_all(&logger);
        result
    }

    fn source(&self) -> Result<SourceId, Error> {
        self.run
            .claim()
            .id()
            .ok_or_else(|| Error::partial("DAV source is not registered"))
    }

    fn collections(&mut self, kind: CollectionKind) -> Result<(), Error> {
        let mut counts = PhaseCounts::default();
        let result = self.source().and_then(|source| {
            PhaseSync {
                run: &self.run,
                source,
                collections: &self.discovery.collections,
                home: (&self.discovery.home_set_url, self.discovery.listing),
                origin: ItemOrigin::Server(Server {
                    client: &self.client,
                    base_url: &self.discovery.home_set_url,
                    multiget_batch: self.config.multiget_batch,
                    dav_connections: self.config.dav_connections,
                }),
            }
            .reconcile(kind, &mut counts)
        });
        *self.run.counts(kind.container()) = counts.container;
        *self.run.counts(kind.item()) = counts.items;
        result
    }

    fn files(&mut self) -> Result<(), Error> {
        self.logger()
            .phase(ObjectType::FileNode.into(), Phase::Fetching);
        let mut file_counts = TypeCounts::default();
        let result = match self.discovery.collections.first() {
            Some(root) => FileTree {
                client: &self.client,
                store: self.run.store(),
                source: self.source()?,
                base_url: &self.discovery.home_set_url,
                dav_connections: self.config.dav_connections,
                options: self.run.options(),
            }
            .reconcile(root, &mut file_counts),
            None => Ok(()),
        };
        *self.run.counts(ObjectType::FileNode) = file_counts;
        result
    }

    fn dry_run(&mut self) -> Result<(), Error> {
        let mut counts = PhaseCounts::default();
        let mut plan = PhasePlan::default();
        let result = self.dry_run_into(&mut counts, &mut plan);
        let (container, item) = match self.phase() {
            Some(kind) => (kind.container(), Some(kind.item())),
            None => (ObjectType::FileNode, None),
        };
        let summary = self.run.summary();
        *summary.counts(container) = counts.container;
        if let Some(item) = item {
            *summary.counts(item) = counts.items;
        }
        if result.is_ok() {
            match item {
                Some(item) => {
                    summary.plan(container).new = plan.containers;
                    summary.plan(item).new = plan.items;
                }
                None => summary.plan(container).new = plan.items,
            }
        }
        result
    }

    fn dry_run_into(&self, counts: &mut PhaseCounts, plan: &mut PhasePlan) -> Result<(), Error> {
        let logger = self.logger();
        let discovery = &self.discovery;
        let container = self
            .phase()
            .map_or(ObjectType::FileNode, |kind| kind.container());
        plan.containers = discovery.collections.len() as u64;
        let webdav = matches!(self.config.kind, DavKindArg::Webdav);
        if discovery.listing == CollectionListing::Incomplete && !webdav {
            logger.warn(format_args!(
                "the listing of {} is incomplete; one failure counted",
                LoggedUrl(&discovery.home_set_url)
            ));
            counts.container.failed += 1;
        }
        logger.note(format_args!(
            "a DAV dry run does not compare with the archive; every {} counts as new",
            container.noun()
        ));
        if webdav {
            return match discovery.collections.first() {
                Some(root) => self.dry_run_tree(root, plan, &mut counts.container.failed),
                None => Ok(()),
            };
        }
        for coll in &discovery.collections {
            let url = Href::join_absolute(&discovery.home_set_url, coll.href.as_str())
                .map_err(Error::partial)?;
            match self
                .client
                .propfind_responses(&url, 1, Propfind::DavItems.body(), &url)
                .map_err(Error::partial)
            {
                Ok(ms) => {
                    plan.items += ms
                        .responses
                        .iter()
                        .filter(|r| !r.props.is_collection)
                        .count() as u64;
                }
                Err(e) if e.aborts_run() => return Err(e),
                Err(e) => {
                    logger.warn(format_args!(
                        "cannot list {} {}: {e}",
                        container.noun(),
                        coll.href.as_str()
                    ));
                    counts.items.failed += 1;
                }
            }
        }
        Ok(())
    }

    fn dry_run_tree(
        &self,
        root: &DiscoveredCollection,
        plan: &mut PhasePlan,
        failed: &mut u64,
    ) -> Result<(), Error> {
        let logger = self.logger();
        let root_href = root.href.as_str();
        let root_url =
            Href::join_absolute(&self.discovery.home_set_url, root_href).map_err(Error::partial)?;
        let mut counted = HashSet::new();
        let mut queue = VecDeque::from([(root_url, root_href.to_owned())]);
        while let Some((url, href)) = queue.pop_front() {
            self.run.checkpoint()?;
            let self_href = Href::parse(&url, "")
                .map(Href::into_string)
                .unwrap_or_default();
            let members = match self
                .client
                .propfind_responses(&url, 1, Propfind::WebdavListing.body(), &url)
                .and_then(|listed| listed.members(&[&self_href, &href]))
                .map_err(Error::partial)
            {
                Ok(members) => members,
                Err(e) if e.aborts_run() => return Err(e),
                Err(e) => {
                    logger.warn(format_args!("cannot list {}: {e}", LoggedUrl(&url)));
                    *failed += 1;
                    continue;
                }
            };
            *failed += members.failed.len() as u64;
            if members.anonymous {
                logger.warn(format_args!(
                    "{} was listed without credentials after a redirect",
                    LoggedUrl(&url)
                ));
                *failed += 1;
            }
            for response in members.present {
                if !response.props.resourcetype_read {
                    logger.warn(format_args!(
                        "{} has no readable resourcetype in the listing of {}",
                        response.href.as_str(),
                        LoggedUrl(&url)
                    ));
                    *failed += 1;
                    continue;
                }
                let child = response.href.as_str();
                if counted.contains(child) {
                    continue;
                }
                plan.items += 1;
                let child = response.href.into_string();
                if response.props.is_collection && child != root_href {
                    let child_url = Href::join_absolute(&url, &child).map_err(Error::partial)?;
                    counted.insert(child.clone());
                    queue.push_back((child_url, child));
                } else {
                    counted.insert(child);
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct PhasePlan {
    containers: u64,
    items: u64,
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/dav/coordinator/tests.rs"]
mod tests;
