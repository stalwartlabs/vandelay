/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::archive::rows::{CalendarEventRecord, CalendarRecord, Subscribed};
use crate::archive::{LocalId, Store};
use crate::error::Error;
use crate::gmail::GmailError;
use crate::import::Upserted;
use crate::sync::TypeCounts;
use crate::sync::calcard::JsCalendarEntry;
use crate::sync::zones::UndefinedZones;
use crate::types::ObjectType;

use super::api::GoogleApi;
use super::coordinator::{CHUNK_SIZE, GoogleCoordinator};
use super::ical::Series;
use super::wire::{CalendarEntry, Event, Reminder};

const BIRTHDAY: &str = "birthday";
const WORKING_LOCATION: &str = "workingLocation";

pub enum EventListing {
    Listed(Vec<Event>),
    Refused(String),
}

pub struct Owned {
    pub entry: CalendarEntry,
    pub events: EventListing,
}

pub struct Calendars {
    pub owned: Vec<Owned>,
    pub foreign: Vec<Box<str>>,
}

struct Placed<'k> {
    key: &'k str,
    existing: Option<LocalId>,
    calendar: LocalId,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Skipped {
    pub birthdays: u64,
    pub working_locations: u64,
}

impl CalendarEntry {
    pub fn is_owned_by(&self, user: &str) -> bool {
        !self.deleted
            && (self.primary
                || self
                    .data_owner
                    .as_deref()
                    .is_some_and(|owner| owner.eq_ignore_ascii_case(user)))
    }

    pub fn name(&self) -> &str {
        self.summary_override
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.summary)
    }
}

impl EventListing {
    pub fn listed(&self) -> &[Event] {
        match self {
            EventListing::Listed(events) => events,
            EventListing::Refused(_) => &[],
        }
    }
}

impl Owned {
    fn holds(&self, key: &str) -> bool {
        key.strip_prefix(&*self.entry.id)
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

impl Calendars {
    pub fn collect(api: &GoogleApi, user: &str) -> Result<Calendars, GmailError> {
        let mut out = Calendars {
            owned: Vec::new(),
            foreign: Vec::new(),
        };
        for entry in api.calendars()? {
            if entry.is_owned_by(user) {
                let events = match api.events(&entry.id) {
                    Ok(events) => EventListing::Listed(events),
                    Err(GmailError::Refused(text)) => EventListing::Refused(text),
                    Err(err) => return Err(err),
                };
                out.owned.push(Owned { entry, events });
            } else if !entry.deleted {
                out.foreign.push(entry.name().into());
            }
        }
        Ok(out)
    }

    pub fn keys(&self) -> (Vec<String>, Vec<String>) {
        let mut skipped = Skipped::default();
        let calendars = self.owned.iter().map(|o| o.entry.id.to_string()).collect();
        let mut events = Vec::new();
        for owned in &self.owned {
            for series in Series::group(owned.events.listed(), &mut skipped) {
                events.push(series.key(&owned.entry.id));
            }
        }
        (calendars, events)
    }

    pub fn refused(&self) -> impl Iterator<Item = (&str, &str)> {
        self.owned.iter().filter_map(|owned| match &owned.events {
            EventListing::Refused(text) => Some((owned.entry.name(), text.as_str())),
            EventListing::Listed(_) => None,
        })
    }

    pub fn left_unread(&self, event_key: &str) -> bool {
        self.owned
            .iter()
            .any(|owned| matches!(owned.events, EventListing::Refused(_)) && owned.holds(event_key))
    }
}

impl<'e> Series<'e> {
    pub fn group(events: &'e [Event], skipped: &mut Skipped) -> Vec<Series<'e>> {
        let mut out: Vec<Series<'e>> = Vec::new();
        let mut masters: HashMap<&str, usize> = HashMap::new();
        for event in events {
            if event.recurring_event_id.is_some() || event.is_cancelled() {
                continue;
            }
            match event.event_type.as_deref() {
                Some(BIRTHDAY) => skipped.birthdays += 1,
                Some(WORKING_LOCATION) => skipped.working_locations += 1,
                _ => {
                    masters.insert(&event.id, out.len());
                    out.push(Series {
                        master: event,
                        overrides: Vec::new(),
                        cancelled: Vec::new(),
                    });
                }
            }
        }
        for event in events {
            let Some(master) = event.recurring_event_id.as_deref() else {
                continue;
            };
            match (
                masters.get(master).and_then(|at| out.get_mut(*at)),
                event.is_cancelled(),
            ) {
                (Some(series), true) => series.cancelled.extend(&event.original_start_time),
                (Some(series), false) => series.overrides.push(event),
                (None, true) => {}
                (None, false) => match event.event_type.as_deref() {
                    Some(BIRTHDAY) => skipped.birthdays += 1,
                    Some(WORKING_LOCATION) => skipped.working_locations += 1,
                    _ => out.push(Series {
                        master: event,
                        overrides: Vec::new(),
                        cancelled: Vec::new(),
                    }),
                },
            }
        }
        out
    }

    pub fn key(&self, calendar: &str) -> String {
        let mut key = String::with_capacity(calendar.len() + 1 + self.master.id.len());
        key.push_str(calendar);
        key.push('/');
        key.push_str(&self.master.id);
        key
    }

    pub fn uses_default_alerts(&self) -> bool {
        self.master
            .reminders
            .as_ref()
            .is_some_and(|r| r.use_default)
    }
}

pub struct DefaultAlerts;

impl DefaultAlerts {
    pub fn json(reminders: &[Reminder]) -> Option<String> {
        if reminders.is_empty() {
            return None;
        }
        let mut alerts = Map::with_capacity(reminders.len());
        for (at, reminder) in reminders.iter().enumerate() {
            let action = if &*reminder.method == "email" {
                "email"
            } else {
                "display"
            };
            alerts.insert(
                format!("google-{at}"),
                json!({
                    "@type": "Alert",
                    "action": action,
                    "trigger": {
                        "@type": "OffsetTrigger",
                        "offset": format!("-PT{}M", reminder.minutes),
                        "relativeTo": "start",
                    },
                }),
            );
        }
        Some(Value::Object(alerts).to_string())
    }
}

impl GoogleCoordinator<'_> {
    pub fn write_calendars(
        &self,
        listing: &Calendars,
        calendar_counts: &mut TypeCounts,
        event_counts: &mut TypeCounts,
    ) -> Result<Skipped, Error> {
        let ids = self.ids();
        let known_calendars = ids.all(ObjectType::Calendar)?;
        let known_events = ids.all(ObjectType::CalendarEvent)?;
        let mut locals: Vec<LocalId> = Vec::with_capacity(listing.owned.len());
        let tx = self.store.begin()?;
        let mut staged = TypeCounts::default();
        for owned in &listing.owned {
            let entry = &owned.entry;
            let alerts = DefaultAlerts::json(&entry.default_reminders);
            let record = CalendarRecord {
                name: entry.name(),
                description: entry.description.as_deref(),
                color: entry.background_color.as_deref(),
                sort_order: 0,
                subscribed: Subscribed::from(entry.selected),
                is_visible: !entry.hidden,
                is_default: entry.primary,
                include_in_availability: "all",
                default_alerts_with_time: alerts.as_deref(),
                default_alerts_without_time: None,
                time_zone: entry.time_zone.as_deref(),
            };
            let store = tx.store();
            let local = match known_calendars.get(&*entry.id) {
                Some(&id) => {
                    Upserted::from(store.calendars().update(id, &record)?).count(&mut staged);
                    id
                }
                None => {
                    let id = store.calendars().insert(&record)?;
                    store
                        .google_ids(self.source)
                        .insert(ObjectType::Calendar, &entry.id, id)?;
                    Upserted::Created.count(&mut staged);
                    id
                }
            };
            locals.push(local);
        }
        tx.commit()?;
        calendar_counts.add(&staged);

        let mut skipped = Skipped::default();
        let mut seen: HashSet<String> = HashSet::with_capacity(known_events.len());
        let mut text = String::new();
        for (owned, &calendar) in listing.owned.iter().zip(&locals) {
            let all = Series::group(owned.events.listed(), &mut skipped);
            for chunk in all.chunks(CHUNK_SIZE) {
                let tx = self.store.begin()?;
                let mut staged = TypeCounts::default();
                for series in chunk {
                    let key = series.key(&owned.entry.id);
                    text.clear();
                    series.render(&mut text);
                    let placed = Placed {
                        key: &key,
                        existing: known_events.get(&key).copied(),
                        calendar,
                    };
                    if let Err(err) =
                        self.write_event(tx.store(), placed, series, &text, &mut staged)
                    {
                        self.options.logger.warn(format_args!(
                            "event {} of calendar {}: {err}",
                            series.uid(),
                            owned.entry.name()
                        ));
                        staged.failed += 1;
                    }
                    seen.insert(key);
                }
                tx.commit()?;
                event_counts.add(&staged);
                self.options.checkpoint(self.store.connection())?;
            }
        }
        self.report_skipped(listing, &skipped);

        let vanished: Vec<(String, LocalId)> = known_events
            .into_iter()
            .filter(|(key, _)| !seen.contains(key) && !listing.left_unread(key))
            .collect();
        self.sweep(ObjectType::CalendarEvent, &vanished, event_counts)?;
        let vanished: Vec<(String, LocalId)> = known_calendars
            .into_iter()
            .filter(|(id, _)| !listing.owned.iter().any(|o| *o.entry.id == **id))
            .collect();
        self.sweep(ObjectType::Calendar, &vanished, calendar_counts)?;
        Ok(skipped)
    }

    fn write_event(
        &self,
        store: Store<'_>,
        placed: Placed<'_>,
        series: &Series<'_>,
        text: &str,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let entries = JsCalendarEntry::parse_all(text, &mut UndefinedZones::default())
            .map_err(|e| Error::Partial(format!("iCalendar parse: {e}")))?;
        let Some(mut first) = entries.into_iter().next() else {
            return Err(Error::Partial("iCalendar contained no entries".to_owned()));
        };
        let extracted = first.take_extracted();
        let data = first.data.to_string();
        let record = CalendarEventRecord {
            calendars: &[placed.calendar],
            is_draft: extracted.is_draft,
            use_default_alerts: series.uses_default_alerts(),
            data_type: first.data_type,
            data: &data,
        };
        let events = store.calendar_events();
        match placed.existing {
            Some(id) => events.update(id, &record).map(Upserted::from),
            None => events.insert(&record).and_then(|id| {
                store
                    .google_ids(self.source)
                    .insert(ObjectType::CalendarEvent, placed.key, id)
                    .map(|()| Upserted::Created)
            }),
        }
        .map_err(Error::partial)?
        .count(counts);
        Ok(())
    }

    fn report_skipped(&self, listing: &Calendars, skipped: &Skipped) {
        let logger = &self.options.logger;
        if !listing.foreign.is_empty() {
            let mut names = String::new();
            for (at, name) in listing.foreign.iter().enumerate() {
                if at > 0 {
                    names.push_str(", ");
                }
                names.push_str(name);
            }
            logger.warn(format_args!(
                "{} calendar(s) shared with or subscribed by this account are not copied \
                 (they are copied from their owner's account, if migrated): {names}",
                listing.foreign.len()
            ));
        }
        if skipped.birthdays > 0 {
            logger.warn(format_args!(
                "{} birthday event(s) are not copied; the birthdays stay on the contacts",
                skipped.birthdays
            ));
        }
        if skipped.working_locations > 0 {
            logger.warn(format_args!(
                "{} Google working location entr(ies) are not copied",
                skipped.working_locations
            ));
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/google/calendar/tests.rs"]
mod tests;
