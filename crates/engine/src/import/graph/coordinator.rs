/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::mem;

use serde_json::Value;

use crate::archive::ids::graph::GraphIds;
use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId, Store};
use crate::error::Error;
use crate::exchange::graph::ResolvedPrincipal;
use crate::exchange::graph::api::Endpoints;
use crate::exchange::graph::client::GraphClient;
use crate::exchange::graph::error::GraphError;
use crate::exchange::graph::types::{EventBodyFormat, MailboxKind, Surfaces};
use crate::import::Enumerated;
use crate::import::graph::auth::GraphAuth;
use crate::import::graph::folders::FolderValue;
use crate::logging::{Logger, Phase};
use crate::net::encode::{Percent, SafeSet};
use crate::net::http::RetryStats;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::tree::{DanglingParent, ParentMap};
use crate::sync::vanish::{Children, OnRowError, RowFailure, VanishedSweep};
use crate::sync::{RunOptions, RunOutcome, Summary, TypeCounts};
use crate::types::ObjectType;

#[derive(Debug)]
pub struct GraphImport {
    pub auth: GraphAuth,
    pub api_base: String,
    pub user_target: Option<String>,
    pub mailbox_kind: MailboxKind,
    pub surfaces: Surfaces,
    pub event_body_format: EventBodyFormat,
    pub graph_connections: usize,
    pub top: usize,
    pub exception_window_years: i32,
    pub contact_photos: ContactPhotos,
    pub event_attachments: EventAttachments,
    pub source_change: SourceChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactPhotos {
    Fetch,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAttachments {
    Fetch,
    Skip,
}

pub const CHUNK_SIZE: usize = 100;
pub const MAX_GRAPH_CONNECTIONS: usize = 16;
pub const MAX_PAGE_SIZE: usize = 1000;
const LABELS: [ObjectType; 7] = [
    ObjectType::Mailbox,
    ObjectType::Email,
    ObjectType::Calendar,
    ObjectType::CalendarEvent,
    ObjectType::AddressBook,
    ObjectType::ContactCard,
    ObjectType::FileNode,
];
const DRY_RUN_LABELS: [ObjectType; 3] = [
    ObjectType::Mailbox,
    ObjectType::Calendar,
    ObjectType::AddressBook,
];

pub struct GraphCoordinator<'a> {
    pub store: Store<'a>,
    pub client: &'a GraphClient,
    pub endpoints: &'a Endpoints,
    pub principal: &'a ResolvedPrincipal,
    pub source: SourceId,
    pub top: usize,
    pub workers: usize,
    pub options: &'a RunOptions,
    pub event_body_format: EventBodyFormat,
    pub exception_window_years: i32,
    pub contact_photos: ContactPhotos,
    pub event_attachments: EventAttachments,
}

impl<'a> GraphCoordinator<'a> {
    pub fn ids(&self) -> GraphIds<'a> {
        self.store.graph_ids(self.source)
    }

    pub fn ids_in<'s>(&self, store: Store<'s>) -> GraphIds<'s> {
        store.graph_ids(self.source)
    }

    pub fn known(&self, ty: ObjectType) -> Result<HashMap<String, LocalId>, Error> {
        Ok(self.ids().all(ty)?)
    }

    pub(super) fn root_listed(
        &self,
        ty: ObjectType,
        found: usize,
        local: &HashMap<String, LocalId>,
        counts: &mut TypeCounts,
    ) -> Enumerated {
        if found > 0 || local.is_empty() {
            return Enumerated::Complete;
        }
        counts.failed += 1;
        self.options.logger.warn(format_args!(
            "the {} listing came back empty although the archive holds {}; nothing is removed",
            ty.noun(),
            local.len()
        ));
        Enumerated::Partial
    }

    pub fn sweep(
        &self,
        ty: ObjectType,
        vanished: &[(String, LocalId)],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let noun = ty.noun();
        let hint = match ty {
            ObjectType::Mailbox => " (live children?)",
            _ => "",
        };
        let logger = &self.options.logger;
        let mut swept = TypeCounts::default();
        VanishedSweep::new(self.store, OnRowError::Count, Children::Restrict).run(
            ty,
            vanished,
            &mut swept,
            |store, graph_id, _| self.ids_in(store).delete(ty, graph_id),
            |graph_id, local_id, failure| match failure {
                RowFailure::Sql(e) => logger.warn(format_args!(
                    "{noun} {graph_id} (local id {local_id}) could not be deleted{hint}: {e}"
                )),
                RowFailure::LiveChildren => logger.warn(format_args!(
                    "{noun} {graph_id} (local id {local_id}) could not be deleted{hint}"
                )),
            },
        )?;
        counts.add(&swept);
        Ok(())
    }

    pub fn parents(&self, ty: ObjectType) -> Result<ParentMap<LocalId>, Error> {
        let mut stmt = self
            .store
            .connection()
            .prepare(&format!("SELECT id, parent_id FROM {}", ty.table()))?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut parents = ParentMap::new(DanglingParent::Counts);
        for row in rows {
            let (id, parent) = row?;
            parents.insert(id, parent);
        }
        Ok(parents)
    }
}

#[derive(Clone, Copy)]
struct UserTarget<'a>(&'a str);

impl UserTarget<'_> {
    fn is_uuid(self) -> bool {
        self.0.len() == 36
            && self.0.chars().enumerate().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => c == '-',
                _ => c.is_ascii_hexdigit(),
            })
    }
}

#[derive(Default)]
struct SurfaceCounts([TypeCounts; LABELS.len()]);

impl SurfaceCounts {
    fn store_into(self, logger: &Logger, summary: &mut Summary) {
        for (label, counts) in LABELS.into_iter().zip(self.0) {
            summary.record(logger, label, counts);
        }
    }
}

struct Session {
    client: GraphClient,
    endpoints: Endpoints,
    principal: ResolvedPrincipal,
    source_url: String,
}

impl GraphImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        if self.mailbox_kind == MailboxKind::Archive {
            return RunOutcome::failed(MailboxKind::archive_refusal());
        }
        let logger = &options.logger.clone();
        let prepared = Archive::open(&options.archive)
            .map_err(Error::from)
            .and_then(|archive| self.connect(&options).map(|session| (archive, session)));
        let (archive, session) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return RunOutcome::failed(error),
        };
        let account_id = self
            .mailbox_kind
            .account_id(&session.principal.id)
            .to_string();
        let key = SourceKey {
            kind: SourceKind::ExchangeGraph,
            url: &session.source_url,
            account_id: &account_id,
        };
        let label = SourceLabel {
            name: Some(&session.principal.user_principal_name),
            username: &session.principal.user_principal_name,
        };
        let mut run = match ImportRun::start_on(archive, options, &key, label, self.source_change) {
            Ok(run) => run,
            Err(error) => return RunOutcome::failed(error),
        };

        let source = match run.claim() {
            SourceClaim::Registered(source) => *source,
            SourceClaim::DryRun(_) => {
                return match self.dry_run(&session) {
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
        let ctx = GraphCoordinator {
            store: run.store(),
            client: &session.client,
            endpoints: &session.endpoints,
            principal: &session.principal,
            source,
            top: self.top.clamp(1, MAX_PAGE_SIZE),
            workers: self.graph_connections.clamp(1, MAX_GRAPH_CONNECTIONS),
            options: run.options(),
            event_body_format: self.event_body_format,
            exception_window_years: self.exception_window_years,
            contact_photos: self.contact_photos,
            event_attachments: self.event_attachments,
        };
        let mut counts = SurfaceCounts::default();
        let result = self.reconcile(&run, &ctx, &mut counts);
        counts.store_into(logger, run.summary());
        let stats = session.client.stats();
        match result {
            Ok(()) => run.finish(stats, GcFailure::Warn),
            Err(error) => run.abort(error, stats),
        }
    }

    fn reconcile(
        &self,
        run: &ImportRun,
        ctx: &GraphCoordinator<'_>,
        counts: &mut SurfaceCounts,
    ) -> Result<(), Error> {
        let [mailboxes, emails, calendars, events, books, contacts, files] = &mut counts.0;
        let logger = &ctx.options.logger;
        if self.surfaces.mail {
            run.checkpoint()?;
            logger.phase(ObjectType::Mailbox.into(), Phase::Enumerating);
            let (folders, listed) = ctx.reconcile_mail_folders(mailboxes)?;
            run.checkpoint()?;
            logger.phase(ObjectType::Email.into(), Phase::Fetching);
            logger.progress_start(ObjectType::Email.into(), None);
            ctx.reconcile_messages(&folders, listed, emails)?;
        }
        if self.surfaces.calendar {
            run.checkpoint()?;
            logger.phase(ObjectType::Calendar.into(), Phase::Enumerating);
            let (found, listed) = ctx.reconcile_calendars(calendars)?;
            run.checkpoint()?;
            logger.phase(ObjectType::CalendarEvent.into(), Phase::Fetching);
            logger.progress_start(ObjectType::CalendarEvent.into(), None);
            ctx.reconcile_events(&found, listed, events)?;
        }
        if self.surfaces.contacts {
            run.checkpoint()?;
            logger.phase(ObjectType::AddressBook.into(), Phase::Enumerating);
            let (found, listed) = ctx.reconcile_address_books(books)?;
            run.checkpoint()?;
            logger.phase(ObjectType::ContactCard.into(), Phase::Fetching);
            logger.progress_start(ObjectType::ContactCard.into(), None);
            ctx.reconcile_contacts(&found, listed, contacts)?;
        }
        if self.surfaces.files {
            run.checkpoint()?;
            logger.phase(ObjectType::FileNode.into(), Phase::Fetching);
            ctx.reconcile_files(files)?;
        }
        Ok(())
    }

    fn dry_run(&self, session: &Session) -> Result<[u64; 3], Error> {
        let client = &session.client;
        let endpoints = &session.endpoints;
        let mut found = [0u64; 3];
        let [mailboxes, calendars, books] = &mut found;
        *mailboxes = GraphImport::enumerate_mail_folders(client, endpoints, self.top)?.len() as u64;
        *calendars = client
            .collect_all_values(&endpoints.calendars(self.top), &[])?
            .iter()
            .filter(|value| !FolderValue(value).is_foreign_calendar(&session.principal))
            .count() as u64;
        *books = client
            .collect_all_values(&endpoints.contact_folders(self.top), &[])?
            .len() as u64;
        Ok(found)
    }

    pub fn enumerate_mail_folders(
        client: &GraphClient,
        endpoints: &Endpoints,
        top: usize,
    ) -> Result<Vec<Value>, GraphError> {
        let mut all = Vec::new();
        let mut frontier: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut visit = |level: Vec<Value>, frontier: &mut Vec<String>| {
            for folder in level {
                let Some(id) = folder.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if seen.insert(id.to_owned()) {
                    frontier.push(id.to_owned());
                    all.push(folder);
                }
            }
        };
        let initial = endpoints.mail_folders_root(top);
        visit(client.collect_all_values(&initial, &[])?, &mut frontier);
        while let Some(parent) = frontier.pop() {
            let url = endpoints.mail_folder_child_folders(&parent, top);
            visit(client.collect_all_values(&url, &[])?, &mut frontier);
        }
        Ok(all)
    }

    fn connect(&self, options: &RunOptions) -> Result<Session, Error> {
        self.auth.check_app_target(self.user_target.as_deref())?;
        let signed_in = self.auth.sign_in(&options.client_options())?;
        let source_url = self.source_url(signed_in.tenant_id.as_deref());
        let client = GraphClient::new(signed_in.token, options.client_options());
        let endpoints = self.endpoints(&client)?;
        let principal = ResolvedPrincipal::resolve(
            &client,
            &endpoints,
            self.user_target.as_deref(),
            signed_in.upn.as_deref(),
        )?;
        Ok(Session {
            client,
            endpoints,
            principal,
            source_url,
        })
    }

    fn endpoints(&self, client: &GraphClient) -> Result<Endpoints, Error> {
        let Some(target) = self.user_target.as_deref() else {
            return Ok(Endpoints::for_me(&self.api_base));
        };
        let resolved = if UserTarget(target).is_uuid() {
            target.to_owned()
        } else {
            self.resolve_user_id(client, target).map_err(|e| match e {
                GraphError::Cancelled(_) => Error::Cancelled,
                GraphError::Vanished => Error::Account(format!("user '{target}' not found")),
                e => Error::Connection(format!("user resolution: {e}")),
            })?
        };
        Ok(Endpoints::for_user(&self.api_base, &resolved))
    }

    fn resolve_user_id(&self, client: &GraphClient, upn_or_id: &str) -> Result<String, GraphError> {
        let mut url = String::with_capacity(self.api_base.len() + upn_or_id.len() + 64);
        url.push_str(self.api_base.trim_end_matches('/'));
        if upn_or_id.starts_with('$') {
            url.push_str("/users('");
            for (i, part) in upn_or_id.split('\'').enumerate() {
                if i > 0 {
                    url.push_str("%27%27");
                }
                Percent::encode_into(&mut url, part, SafeSet::Unreserved);
            }
            url.push_str("')");
        } else {
            url.push_str("/users/");
            Percent::encode_into(&mut url, upn_or_id, SafeSet::Unreserved);
        }
        url.push_str("?$select=id,userPrincipalName");
        let mut body = client.get_json(&url)?;
        match body.get_mut("id") {
            Some(Value::String(id)) => Ok(mem::take(id)),
            _ => Err(GraphError::Malformed(
                "user resolution missing id".to_owned(),
            )),
        }
    }

    fn source_url(&self, tenant_id: Option<&str>) -> String {
        format!(
            "{}|{}",
            self.auth.source_authority(tenant_id).trim_end_matches('/'),
            self.api_base.trim_end_matches('/')
        )
    }
}

impl ResolvedPrincipal {
    fn resolve(
        client: &GraphClient,
        endpoints: &Endpoints,
        user_target: Option<&str>,
        fallback_upn: Option<&str>,
    ) -> Result<ResolvedPrincipal, Error> {
        let mut value = client
            .get_json(&endpoints.me_select_id_upn())
            .map_err(|e| match (e, user_target) {
                (GraphError::Vanished, Some(user)) => {
                    Error::Account(format!("user '{user}' not found"))
                }
                (e, _) => Error::from(e),
            })?;
        let id = match value.get_mut("id") {
            Some(Value::String(id)) => mem::take(id),
            _ => return Err(Error::Connection("graph principal has no id".to_owned())),
        };
        let user_principal_name = match value.get_mut("userPrincipalName") {
            Some(Value::String(upn)) => mem::take(upn),
            _ => fallback_upn.map(str::to_owned).unwrap_or_default(),
        };
        let mail = match value.get_mut("mail") {
            Some(Value::String(mail)) => mem::take(mail),
            _ => String::new(),
        };
        Ok(ResolvedPrincipal {
            id,
            user_principal_name,
            mail,
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/graph/coordinator/tests.rs"]
mod tests;
