/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod api;
pub mod calendar;
pub mod contacts;
mod coordinator;
pub mod ical;
pub mod vcard;
pub mod wire;

pub use api::{CALENDAR_API, GoogleApi, PEOPLE_API};

use std::collections::HashMap;

use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId};
use crate::error::Error;
use crate::gmail::{GmailClient, GmailError};
use crate::jmap::session::SessionUrl;
use crate::logging::{Logger, Phase};
use crate::net::token::TokenSource;
use crate::sync::diff::IdDiff;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::{NotCopied, PlanCounts, RunOptions, RunOutcome, Summary, TypeCounts};
use crate::types::ObjectType;

use self::calendar::{Calendars, Skipped};
use self::contacts::Contacts;
use self::coordinator::GoogleCoordinator;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surfaces {
    Calendars,
    Contacts,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherContacts {
    Include,
    Exclude,
}

pub struct GoogleImport {
    pub calendar_base: String,
    pub people_base: String,
    pub user: String,
    pub token: TokenSource,
    pub surfaces: Surfaces,
    pub other_contacts: OtherContacts,
    pub source_change: SourceChange,
}

struct Listing {
    calendars: Option<Calendars>,
    contacts: Option<Contacts>,
}

impl Surfaces {
    pub const fn calendars(self) -> bool {
        matches!(self, Surfaces::Calendars | Surfaces::Both)
    }

    pub const fn contacts(self) -> bool {
        matches!(self, Surfaces::Contacts | Surfaces::Both)
    }
}

impl GoogleImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let logger = options.logger.clone();
        let account = self.user.to_lowercase();
        let api = GoogleApi::new(
            GmailClient::new(self.token, options.client_options()),
            &self.calendar_base,
            &self.people_base,
            &account,
        );
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(err) => return RunOutcome::failed(err.into()),
        };
        let archived = SessionUrl(self.calendar_base.trim_end_matches('/')).archived();
        let key = SourceKey {
            kind: SourceKind::Google,
            url: &archived,
            account_id: &account,
        };
        let label = SourceLabel {
            name: Some(&self.user),
            username: &self.user,
        };
        let mut run = match ImportRun::start_on(archive, options, &key, label, self.source_change) {
            Ok(run) => run,
            Err(err) => return RunOutcome::failed(err),
        };
        let listing = match GoogleImport::collect(
            &api,
            &account,
            self.surfaces,
            self.other_contacts,
            &logger,
            &mut run,
        ) {
            Ok(listing) => listing,
            Err(err) => return run.abort(err, api.client().stats()),
        };
        let source = match *run.claim() {
            SourceClaim::Registered(source) => source,
            SourceClaim::DryRun(source) => {
                let planned = GoogleImport::plan(&run, &listing, source);
                let stats = api.client().stats();
                return match planned {
                    Ok(plans) => {
                        for (ty, diff) in plans {
                            let counts = TypeCounts {
                                created: diff.new,
                                ..TypeCounts::default()
                            };
                            *run.summary().plan(ty) = diff;
                            run.summary().record(&logger, ty, counts);
                        }
                        run.finish(stats, GcFailure::Warn)
                    }
                    Err(err) => run.abort(err, stats),
                };
            }
        };
        let ctx = GoogleCoordinator {
            store: run.store(),
            api: &api,
            source,
            options: run.options(),
        };
        let mut counts: [TypeCounts; 4] = Default::default();
        let result = ctx.write(&listing, &mut counts);
        for (ty, counts) in TYPES.into_iter().zip(counts) {
            if GoogleImport::listed(&listing, ty) {
                run.summary().record(&logger, ty, counts);
            }
        }
        if let Ok(Skipped {
            working_locations: 1..,
            ..
        }) = result
        {
            run.summary().not_copied.push(NotCopied::note(format!(
                "Google working location entries of {account} are not migrated"
            )));
        }
        let stats = api.client().stats();
        match result {
            Ok(_) => run.finish(stats, GcFailure::Warn),
            Err(err) => run.abort(err, stats),
        }
    }

    fn collect(
        api: &GoogleApi,
        account: &str,
        surfaces: Surfaces,
        other: OtherContacts,
        logger: &Logger,
        run: &mut ImportRun,
    ) -> Result<Listing, Error> {
        let calendars = if surfaces.calendars() {
            logger.phase(ObjectType::Calendar.into(), Phase::Enumerating);
            let listed = Calendars::collect(api, account);
            let found =
                GoogleImport::readable(logger, run.summary(), account, "calendars", listed)?;
            if let Some(found) = &found {
                for (name, text) in found.refused() {
                    logger.warn(format_args!(
                        "events of Google calendar {name} are not read and nothing archived is removed: \
                         Google refused the listing ({text})"
                    ));
                    run.summary().not_copied.push(NotCopied::note(format!(
                        "Events of Google calendar {name} of {account} are not migrated: Google \
                         refused the listing ({text}); anything archived on an earlier run is kept"
                    )));
                }
            }
            found
        } else {
            None
        };
        run.checkpoint()?;
        let contacts = if surfaces.contacts() {
            logger.phase(ObjectType::AddressBook.into(), Phase::Enumerating);
            let listed = Contacts::collect(api, other);
            let found = GoogleImport::readable(logger, run.summary(), account, "contacts", listed)?;
            if let Some(text) = found
                .as_ref()
                .and_then(|found| found.other_refused.as_deref())
            {
                logger.warn(format_args!(
                    "Google Other contacts are not read and nothing archived is removed: \
                     Google refused the listing ({text})"
                ));
                run.summary().not_copied.push(NotCopied::note(format!(
                    "Google Other contacts of {account} are not migrated: Google refused the \
                     listing ({text}); anything archived on an earlier run is kept"
                )));
            }
            found
        } else {
            None
        };
        run.checkpoint()?;
        Ok(Listing {
            calendars,
            contacts,
        })
    }

    fn readable<T>(
        logger: &Logger,
        summary: &mut Summary,
        account: &str,
        what: &str,
        listed: Result<T, GmailError>,
    ) -> Result<Option<T>, Error> {
        match listed {
            Ok(found) => Ok(Some(found)),
            Err(GmailError::NotACalendarUser(text)) => {
                logger.warn(format_args!(
                    "Google {what} are not read: Google reports that {account} cannot use Google Calendar ({text})"
                ));
                summary.not_copied.push(NotCopied::note(format!(
                    "No Google calendars of {account} are copied: Google reports that {account} \
                     cannot use Google Calendar (the user never opened it, or Calendar is turned \
                     off for the user); if it is turned off, turn it on and run a delta"
                )));
                Ok(None)
            }
            Err(GmailError::Refused(text)) => {
                logger.warn(format_args!(
                    "Google {what} are not read and nothing archived is removed: Google refused the listing ({text})"
                ));
                summary.not_copied.push(NotCopied::note(format!(
                    "Google {what} of {account} are not migrated: Google refused the listing ({text}); \
                     anything archived on an earlier run is kept"
                )));
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }

    fn listed(listing: &Listing, ty: ObjectType) -> bool {
        match ty {
            ObjectType::Calendar | ObjectType::CalendarEvent => listing.calendars.is_some(),
            _ => listing.contacts.is_some(),
        }
    }

    fn plan(
        run: &ImportRun,
        listing: &Listing,
        source: Option<SourceId>,
    ) -> Result<Vec<(ObjectType, PlanCounts)>, Error> {
        let known = |ty: ObjectType| -> Result<HashMap<String, LocalId>, Error> {
            match source {
                Some(source) => Ok(run.store().google_ids(source).all(ty)?),
                None => Ok(HashMap::new()),
            }
        };
        let plan = |diff: IdDiff<String>| PlanCounts {
            new: diff.new.len() as u64,
            present: diff.present.len() as u64,
            vanished: diff.vanished.len() as u64,
        };
        let mut out = Vec::with_capacity(TYPES.len());
        let mut add = |ty: ObjectType,
                       keys: Vec<String>,
                       unread: &dyn Fn(&str) -> bool|
         -> Result<(), Error> {
            let mut known = known(ty)?;
            known.retain(|key, _| !unread(key));
            out.push((ty, plan(IdDiff::compute(keys, &known))));
            Ok(())
        };
        if let Some(found) = &listing.calendars {
            let (calendars, events) = found.keys();
            let unread = |key: &str| found.left_unread(key);
            add(ObjectType::Calendar, calendars, &unread)?;
            add(ObjectType::CalendarEvent, events, &unread)?;
        }
        if let Some(found) = &listing.contacts {
            let (books, cards) = found.keys();
            let unread = |key: &str| found.left_unread(key);
            add(ObjectType::AddressBook, books, &unread)?;
            add(ObjectType::ContactCard, cards, &unread)?;
        }
        Ok(out)
    }
}

impl GoogleCoordinator<'_> {
    fn write(&self, listing: &Listing, counts: &mut [TypeCounts; 4]) -> Result<Skipped, Error> {
        let [calendars, events, books, cards] = counts;
        let skipped = match &listing.calendars {
            Some(found) => self.write_calendars(found, calendars, events)?,
            None => Skipped::default(),
        };
        if let Some(found) = &listing.contacts {
            self.write_contacts(found, books, cards)?;
        }
        Ok(skipped)
    }
}

const TYPES: [ObjectType; 4] = [
    ObjectType::Calendar,
    ObjectType::CalendarEvent,
    ObjectType::AddressBook,
    ObjectType::ContactCard,
];

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/google/tests.rs"]
mod tests;
