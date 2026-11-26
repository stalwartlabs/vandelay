/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::archive::sources::{SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId};
use crate::error::Error;
use crate::import::{Progress, Upserted};
use crate::logging::Phase;
use crate::managesieve::error::SieveError;
use crate::managesieve::session::{SIEVE, SieveSession};
use crate::net::backoff::{Fault, Retryable};
use crate::net::stream::{Connector, Endpoint};
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::{RunOptions, RunOutcome, Summary, TypeCounts};
use crate::types::ObjectType;

use super::ManageSieveImport;
use super::control::Control;
use super::plan::{
    Action, LocalScripts, Plan, PresentOutcome, ScriptWriter, ServerScript, Unreadable,
};

struct SieveRun {
    run: ImportRun,
    control: Control,
    counts: TypeCounts,
}

impl ManageSieveImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let failed = |error: Error| RunOutcome {
            summary: Summary::default(),
            error: Some(error),
        };
        let logger = &options.logger.clone();
        if options.threads > 1 {
            logger.progress(format_args!(
                "ManageSieve import runs on one thread; --threads is ignored"
            ));
        }
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return failed(e.into()),
        };
        let ManageSieveImport {
            url,
            auth,
            cleartext,
            source_change,
        } = self;
        let session = match Endpoint::parse(&url, &SIEVE).and_then(|endpoint| {
            let connector = Connector::new(&options.tls).map_err(Error::connection)?;
            Ok(SieveSession::new(
                connector,
                endpoint,
                cleartext,
                auth,
                options.client_options(),
            ))
        }) {
            Ok(session) => session,
            Err(e) => return failed(e),
        };
        let client = match session.open() {
            Ok(client) => client,
            Err(e) => return failed(e),
        };
        let session_url = session.session_url();
        let account_id = session.account_id().to_owned();
        let key = SourceKey {
            kind: SourceKind::ManageSieve,
            url: &session_url,
            account_id: &account_id,
        };
        let label = SourceLabel {
            name: Some(&account_id),
            username: &account_id,
        };
        let max_retries = options.max_retries;
        let run = match ImportRun::start_on(archive, options, &key, label, source_change) {
            Ok(run) => run,
            Err(e) => return failed(e),
        };
        let mut sieve = SieveRun {
            run,
            control: Control::new(client, session, max_retries),
            counts: TypeCounts::default(),
        };
        let result = sieve.execute();
        sieve.finish(result)
    }
}

impl SieveRun {
    fn execute(&mut self) -> Result<(), Error> {
        self.run.checkpoint()?;
        self.run
            .options()
            .logger
            .phase(ObjectType::SieveScript.into(), Phase::Fetching);
        let mut unreadable = Vec::new();
        let server = self.fetch_scripts(&mut unreadable)?;
        self.run.checkpoint()?;
        match *self.run.claim() {
            SourceClaim::DryRun(source) => self.dry_run(source, &server, &unreadable),
            SourceClaim::Registered(source) => self.apply(source, &server, &unreadable),
        }
    }

    fn fetch_scripts(
        &mut self,
        unreadable: &mut Vec<Unreadable>,
    ) -> Result<Vec<ServerScript>, Error> {
        let listing = self.control.listscripts()?;
        let logger = &self.run.options().logger.clone();
        let mut server = Vec::with_capacity(listing.len());
        let mut progress = Progress::new(
            ObjectType::SieveScript,
            Some(listing.len() as u64),
            self.run.options(),
        );
        for listed in listing {
            self.run.checkpoint()?;
            let name = listed.name;
            match self.control.getscript(&name) {
                Ok(bytes) => {
                    progress.advance(logger, bytes.len() as u64);
                    server.push(ServerScript::new(name, listed.active, bytes));
                }
                Err(SieveError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(e) if e.is_referral() => {
                    return Err(Error::Connection(format!(
                        "ManageSieve referral on GETSCRIPT {name:?}: {e}; vandelay does not follow referrals"
                    )));
                }
                Err(e) if e.fault() == Fault::TransportDrop => {
                    return Err(Error::Connection(format!(
                        "GETSCRIPT {name:?} transport drop exhausted retries: {e}"
                    )));
                }
                Err(e) => {
                    logger.warn(format_args!("GETSCRIPT \"{name}\" failed; skipped: {e}"));
                    self.counts.failed += 1;
                    progress.advance(logger, 0);
                    unreadable.push(Unreadable {
                        name,
                        active: listed.active,
                    });
                }
            }
        }
        Ok(server)
    }

    fn dry_run(
        &mut self,
        source: Option<SourceId>,
        server: &[ServerScript],
        unreadable: &[Unreadable],
    ) -> Result<(), Error> {
        let local = match source {
            Some(source) => LocalScripts::load(self.run.store(), source)?,
            None => LocalScripts::default(),
        };
        *self.run.summary().plan(ObjectType::SieveScript) =
            Plan::compute(server, unreadable, &local).counts();
        Ok(())
    }

    fn apply(
        &mut self,
        source: SourceId,
        server: &[ServerScript],
        unreadable: &[Unreadable],
    ) -> Result<(), Error> {
        let logger = &self.run.options().logger.clone();
        let local = LocalScripts::load(self.run.store(), source)?;
        let mut active: Option<LocalId> = None;
        let mut active_only = 0;
        for action in Plan::compute(server, unreadable, &local).actions {
            match action {
                Action::New(script) => match self.write(source, |writer| writer.insert(script))? {
                    Ok(local) => {
                        if script.active {
                            active = Some(local);
                        }
                        Upserted::Created.count(&mut self.counts);
                    }
                    Err(e) => {
                        logger.warn(format_args!(
                            "cannot store sieve script \"{}\": {e}",
                            script.name
                        ));
                        self.counts.failed += 1;
                    }
                },
                Action::Present {
                    script,
                    local,
                    stored,
                    outcome,
                } => {
                    match outcome {
                        PresentOutcome::Unchanged => {}
                        PresentOutcome::ActiveOnly => active_only += 1,
                        PresentOutcome::ContentUpdated => {
                            match self.write(source, |writer| {
                                writer.update_content(local, stored, script)
                            })? {
                                Ok(()) => Upserted::Changed.count(&mut self.counts),
                                Err(e) => {
                                    logger.warn(format_args!(
                                        "cannot update sieve script \"{}\": {e}",
                                        script.name
                                    ));
                                    self.counts.failed += 1;
                                }
                            }
                        }
                    }
                    if script.active {
                        active = Some(local);
                    }
                }
                Action::Unreadable {
                    local,
                    active: true,
                } => active = Some(local),
                Action::Unreadable { active: false, .. } => {}
                Action::Vanished { name, local } => {
                    match self.write(source, |writer| writer.delete(name, local))? {
                        Ok(()) => self.counts.deleted += 1,
                        Err(e) => {
                            logger.warn(format_args!("cannot delete sieve script \"{name}\": {e}"));
                            self.counts.failed += 1;
                        }
                    }
                }
            }
        }
        let assigned = self.write(source, |writer| writer.assign_active(active))?;
        if assigned.is_ok() {
            self.counts.updated += active_only;
        }
        assigned
    }

    fn write<T>(
        &mut self,
        source: SourceId,
        op: impl FnOnce(ScriptWriter<'_>) -> Result<T, Error>,
    ) -> Result<Result<T, Error>, Error> {
        let tx = self.run.archive().transaction()?;
        let written = op(ScriptWriter {
            store: tx.store(),
            source,
        });
        if written.is_ok() {
            tx.commit()?;
        }
        Ok(written)
    }

    fn finish(self, result: Result<(), Error>) -> RunOutcome {
        let SieveRun {
            mut run,
            mut control,
            counts,
        } = self;
        let logger = run.options().logger.clone();
        let summary = run.summary();
        summary.record(&logger, ObjectType::SieveScript, counts);
        let stats = control.stats();
        if let Err(error) = result {
            return run.abort(error, stats);
        }
        control.logout();
        run.finish(stats, GcFailure::Abort)
    }
}
