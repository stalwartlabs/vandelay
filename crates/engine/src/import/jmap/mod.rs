/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod blobs;
mod kinds;
mod reconcile;
mod tree;

use std::mem;
use std::sync::Arc;

use serde_json::Value;

use self::kinds::IMPORT_ORDER;
use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, SourceId, Store};
use crate::error::Error;
use crate::jmap::account::AccountSelector;
use crate::jmap::connect::{ConnectConfig, JmapAccount};
use crate::jmap::http::JmapClient;
use crate::jmap::request::URN_VACATION_RESPONSE;
use crate::jmap::session::SessionUrl;
use crate::jmap::wire::JmapId;
use crate::jmap::wire::vacation_response::{self, VacationResponse};
use crate::logging::{Initial, Phase};
use crate::net::auth::Auth;
use crate::sync::diff::IdDiff;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::{PlanCounts, RunMode, RunOptions, RunOutcome, Summary, SummaryType, TypeCounts};
use crate::types::{ObjectType, ObjectTypes};

const BEARER_USERNAME: &str = "(bearer)";

pub struct JmapImport {
    pub connect: ConnectConfig,
    pub objects: Option<ObjectTypes>,
    pub source_change: SourceChange,
}

impl JmapImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return RunOutcome::failed(Error::from(e)),
        };
        let client = JmapClient::new(self.connect.auth.clone(), options.client_options());
        let account = match JmapAccount::connect(client, &self.connect) {
            Ok(account) => Arc::new(account),
            Err(e) => return RunOutcome::failed(e),
        };
        let username = match account.client().auth() {
            Auth::Basic { user, .. } | Auth::Header { user, .. } => user,
            Auth::Bearer { .. } => BEARER_USERNAME,
        };
        let url = SessionUrl(&self.connect.url).archived();
        let clean = SourceKey {
            kind: SourceKind::Jmap,
            url: &url,
            account_id: account.account_id(),
        };
        let store = archive.store();
        let stored = match JmapImport::stored_url(store, &clean, username, options.mode) {
            Ok(stored) => stored,
            Err(e) => return RunOutcome::failed(Error::from(e)),
        };
        let key = SourceKey {
            url: stored.as_deref().unwrap_or(&url),
            ..clean
        };
        let label = SourceLabel {
            name: match &self.connect.account {
                AccountSelector::Name(name) => Some(name),
                AccountSelector::Id(_) => None,
            },
            username,
        };
        let mut run = match ImportRun::start_on(archive, options, &key, label, self.source_change) {
            Ok(run) => run,
            Err(e) => return RunOutcome::failed(e),
        };

        let mut summary = Summary::default();
        let result = self
            .import_types(&run, &account, &mut summary)
            .and_then(|()| run.options().cancel.check());
        let stats = account.client().stats();
        let plan = mem::take(&mut summary.plan);
        *run.summary() = summary;
        match result {
            Err(e) => run.abort(e, stats),
            Ok(()) if matches!(run.claim(), SourceClaim::DryRun(_)) => RunOutcome {
                summary: Summary {
                    per_type: mem::take(&mut run.summary().per_type),
                    plan,
                    ..Summary::default()
                },
                error: None,
            },
            Ok(()) => run.finish(stats, GcFailure::WarnAsPartial),
        }
    }

    fn work_list<'a>(&'a self, account: &'a JmapAccount) -> impl Iterator<Item = ObjectType> + 'a {
        IMPORT_ORDER.into_iter().filter(move |ty| {
            account.supports(*ty) && self.objects.as_ref().is_none_or(|s| s.contains(ty))
        })
    }

    fn import_types(
        &self,
        run: &ImportRun,
        account: &Arc<JmapAccount>,
        summary: &mut Summary,
    ) -> Result<(), Error> {
        let logger = &run.options().logger.clone();
        let store = run.store();
        match *run.claim() {
            SourceClaim::DryRun(found) => {
                for ty in self.work_list(account) {
                    run.checkpoint()?;
                    logger.info(format_args!("Importing {}", Initial::Lower(ty.label())));
                    logger.phase(ty.into(), Phase::Enumerating);
                    let result = Listing::plan(store, found, account, ty)
                        .map(|plan| *summary.plan(ty) = plan);
                    summary.settle(logger, ty.into(), result, Some(TypeCounts::default()))?;
                }
                Ok(())
            }
            SourceClaim::Registered(source) => {
                let importer = JmapImporter {
                    store,
                    source,
                    account,
                    threads: run.options().threads,
                    options: run.options(),
                };
                for ty in self.work_list(account) {
                    run.checkpoint()?;
                    logger.info(format_args!("Importing {}", Initial::Lower(ty.label())));
                    logger.phase(ty.into(), Phase::Enumerating);
                    let mut counts = TypeCounts::default();
                    let result = importer.reconcile(ty, &mut counts);
                    summary.settle(logger, ty.into(), result, Some(counts))?;
                }
                if self
                    .objects
                    .as_ref()
                    .is_none_or(|s| s.contains(&ObjectType::SieveScript))
                    && account
                        .session()
                        .may_support(account.account_id(), URN_VACATION_RESPONSE)
                {
                    run.checkpoint()?;
                    logger.info(format_args!("Importing the vacation response"));
                    logger.phase(SummaryType::VacationResponse, Phase::Enumerating);
                    let mut counts = TypeCounts::default();
                    let result = importer
                        .import_vacation_response()
                        .map(|imported| counts = imported);
                    summary.settle(logger, SummaryType::VacationResponse, result, Some(counts))?;
                }
                Ok(())
            }
        }
    }
}

struct Listing {
    ids: Vec<String>,
    preloaded: Option<Vec<Value>>,
    state: Option<String>,
}

impl Listing {
    fn plan(
        store: Store<'_>,
        source: Option<SourceId>,
        account: &JmapAccount,
        ty: ObjectType,
    ) -> Result<PlanCounts, Error> {
        let local = match source {
            Some(source) => store.jmap_ids(source).all(ty).map_err(Error::partial)?,
            None => Default::default(),
        };
        let listing = Listing::fetch(account, ty)?;
        Ok(IdDiff::compute(listing.ids, &local).plan())
    }

    fn fetch(account: &JmapAccount, ty: ObjectType) -> Result<Listing, Error> {
        if ty.is_queryless() {
            let got = account.get_all::<Value>(ty.jmap_name())?;
            let ids = got
                .list
                .iter()
                .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();
            Ok(Listing {
                ids,
                preloaded: Some(got.list),
                state: got.state,
            })
        } else {
            let ids = account.query_all_ids(ty.jmap_name())?;
            Ok(Listing {
                ids: ids.into_iter().map(|JmapId(id)| id).collect(),
                preloaded: None,
                state: None,
            })
        }
    }
}

struct JmapImporter<'a> {
    store: Store<'a>,
    source: SourceId,
    account: &'a Arc<JmapAccount>,
    threads: usize,
    options: &'a RunOptions,
}

impl JmapImporter<'_> {
    fn import_vacation_response(&self) -> Result<TypeCounts, Error> {
        let got = self
            .account
            .get_all::<VacationResponse>(vacation_response::TYPE_NAME)?;
        self.store
            .vacation()
            .reconcile(self.source, got.list.iter().find(|v| !v.is_unset()))
    }
}

impl JmapImport {
    fn stored_url(
        store: Store<'_>,
        key: &SourceKey<'_>,
        username: &str,
        mode: RunMode,
    ) -> rusqlite::Result<Option<String>> {
        let sources = store.sources();
        for other in sources.others(key)? {
            if other.account_id != key.account_id
                || other.username != username
                || SessionUrl(&other.url).archived() != key.url
            {
                continue;
            }
            match mode {
                RunMode::Apply => sources.rekey_url(other.id, key.url)?,
                RunMode::DryRun if sources.find(key)?.is_none() => return Ok(Some(other.url)),
                RunMode::DryRun => {}
            }
        }
        Ok(None)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/jmap/tests.rs"]
mod tests;
