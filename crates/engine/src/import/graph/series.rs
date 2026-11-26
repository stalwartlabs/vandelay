/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use rusqlite::{OptionalExtension, params};
use serde_json::map::Entry;
use serde_json::{Map, Value, json};

use crate::archive::LocalId;
use crate::error::Error;
use crate::exchange::date::{AllDayKey, WireDate};
use crate::exchange::graph::api::{EXCEPTION_WINDOW_MAX_DAYS, PREFER_TIMEZONE_UTC};
use crate::exchange::graph::calendar_map::{ConvertedEvent, GraphEvent};
use crate::exchange::graph::error::GraphError;
use crate::exchange::graph::expand::JsRule;
use crate::exchange::graph::recurrence::GraphRecurrence;
use crate::exchange::jscalendar::OverridePatch;
use crate::exchange::tz::ZoneId;
use crate::import::{Enumerated, Upserted};
use crate::logging::Counted;
use crate::sync::TypeCounts;
use crate::types::ObjectType;

use super::coordinator::GraphCoordinator;

const DAYS_PER_YEAR: i64 = 365;
const DATE_FORMAT: &str = "%Y-%m-%d";
const WINDOW_BOUND_FORMAT: &str = "%Y-%m-%dT00:00:00";
const LOCAL_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";
const LOCAL_FRACTION_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.f";
const OVERRIDES: &str = "recurrenceOverrides";
const EDGE_MARGIN_DAYS: i64 = 2;
const RESPONSE_ZONE: &str = "Etc/UTC";

#[derive(Debug, Clone, Copy)]
pub struct ExceptionWindow {
    from: NaiveDate,
    to: NaiveDate,
}

impl ExceptionWindow {
    pub fn around_today(years: i32) -> [ExceptionWindow; 2] {
        let today = Utc::now().date_naive();
        let span = Duration::days(
            i64::from(years.max(1))
                .saturating_mul(DAYS_PER_YEAR)
                .min(EXCEPTION_WINDOW_MAX_DAYS),
        );
        [
            ExceptionWindow {
                from: today - span,
                to: today,
            },
            ExceptionWindow {
                from: today,
                to: today + span,
            },
        ]
    }

    fn bounds(self) -> (String, String) {
        (
            self.from.format(WINDOW_BOUND_FORMAT).to_string(),
            self.to.format(WINDOW_BOUND_FORMAT).to_string(),
        )
    }

    fn decidable([past, future]: [ExceptionWindow; 2]) -> [ExceptionWindow; 2] {
        let margin = Duration::days(EDGE_MARGIN_DAYS);
        [
            ExceptionWindow {
                from: past.from + margin,
                ..past
            },
            ExceptionWindow {
                to: future.to - margin,
                ..future
            },
        ]
    }
}

struct Occurrence {
    start: String,
    zone: Option<String>,
}

struct ResponseTime<'a>(&'a str);

impl ResponseTime<'_> {
    fn in_utc(self) -> String {
        WireDate(self.0)
            .utc_in(RESPONSE_ZONE)
            .unwrap_or_else(|| self.0.to_owned())
    }
}

pub struct OverrideKey;

impl OverrideKey {
    pub fn normalise(raw: &str, master_tz: Option<&str>) -> String {
        if let Some(tz_name) = master_tz
            && let Some(local) = OverrideKey::to_local(raw, tz_name)
        {
            return local;
        }
        OverrideKey::strip_offset_and_fraction(raw)
    }

    fn to_local(raw: &str, tz_name: &str) -> Option<String> {
        let tz: Tz = tz_name.parse().ok()?;
        let local = match DateTime::parse_from_rfc3339(raw) {
            Ok(parsed) => tz.from_utc_datetime(&parsed.naive_utc()).naive_local(),
            Err(_) => NaiveDateTime::parse_from_str(raw, LOCAL_FRACTION_FORMAT)
                .or_else(|_| NaiveDateTime::parse_from_str(raw, LOCAL_FORMAT))
                .ok()?,
        };
        Some(local.format(LOCAL_FORMAT).to_string())
    }

    fn strip_offset_and_fraction(raw: &str) -> String {
        let no_offset = if let Some((head, _)) = raw.split_once('Z') {
            head
        } else if let Some((head, _)) = raw.split_once('+') {
            head
        } else if let Some((head, _)) = raw.rsplit_once('-')
            && head.len() > 10
        {
            head
        } else {
            raw
        };
        let trimmed = no_offset
            .split_once('.')
            .map_or(no_offset, |(head, _)| head);
        if trimmed.contains('T') {
            trimmed.to_owned()
        } else {
            format!("{trimmed}T00:00:00")
        }
    }
}

struct MasterCard {
    data: Value,
    changed: bool,
}

impl MasterCard {
    fn new(data: Value) -> MasterCard {
        MasterCard {
            data,
            changed: false,
        }
    }

    fn key(&self, utc: &str, zone: Option<&str>) -> String {
        if self.data.get("showWithoutTime").and_then(Value::as_bool) == Some(true)
            && let Some(date) = WireDate(utc).all_day(zone)
        {
            return AllDayKey(date).to_string();
        }
        OverrideKey::normalise(utc, self.data.get("timeZone").and_then(Value::as_str))
    }

    fn local_date(&self, utc: &str, zone: Option<&str>) -> String {
        let mut key = self.key(utc, zone);
        if let Some((date, _)) = key.split_once('T') {
            let len = date.len();
            key.truncate(len);
        }
        key
    }

    fn overrides(&mut self) -> Option<&mut Map<String, Value>> {
        self.data
            .as_object_mut()?
            .entry(OVERRIDES)
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
    }

    fn set_override(&mut self, key: String, patch: Value) {
        let Some(overrides) = self.overrides() else {
            return;
        };
        let changed = match overrides.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(patch);
                true
            }
            Entry::Occupied(mut slot) if *slot.get() != patch => {
                slot.insert(patch);
                true
            }
            Entry::Occupied(_) => false,
        };
        self.changed |= changed;
    }

    fn exclude(&mut self, keys: Vec<String>) {
        if keys.is_empty() {
            return;
        }
        let Some(overrides) = self.overrides() else {
            return;
        };
        let mut changed = false;
        for key in keys {
            if let Entry::Vacant(slot) = overrides.entry(key) {
                slot.insert(json!({"excluded": true}));
                changed = true;
            }
        }
        self.changed |= changed;
    }

    fn cancelled_keys(
        &self,
        occurrences: &[Occurrence],
        exceptions: &[&ConvertedEvent],
        windows: &[ExceptionWindow],
    ) -> Vec<String> {
        let Some(rule) = self.data.get("recurrenceRule") else {
            return Vec::new();
        };
        let Some(start) = self.data.get("start").and_then(Value::as_str) else {
            return Vec::new();
        };
        let (start_date, start_time) = start.split_once('T').unwrap_or((start, "00:00:00"));
        let Ok(series_start) = NaiveDate::parse_from_str(start_date, DATE_FORMAT) else {
            return Vec::new();
        };
        let Some(pattern) = JsRule(rule).to_graph_pattern(series_start) else {
            return Vec::new();
        };
        let mut actual: HashSet<String> =
            HashSet::with_capacity(occurrences.len() + exceptions.len());
        for occurrence in occurrences {
            actual.insert(self.local_date(&occurrence.start, occurrence.zone.as_deref()));
        }
        for exception in exceptions {
            if let Some(raw) = exception.original_start.as_deref() {
                actual.insert(self.local_date(raw, exception.zone.as_deref()));
            }
        }

        let last_returned = actual
            .iter()
            .max()
            .and_then(|date| NaiveDate::parse_from_str(date, DATE_FORMAT).ok());
        let Some(decided_to) = windows.iter().map(|w| w.to).max() else {
            return Vec::new();
        };
        let horizon = decided_to + Duration::days(EXCEPTION_WINDOW_MAX_DAYS);
        let until = last_returned.map_or(decided_to, |last| last.clamp(decided_to, horizon));
        let Some(expected) = GraphRecurrence(&pattern).expected_dates(series_start, until) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut key = String::new();
        let mut on_rule = 0;
        for date in expected {
            key.clear();
            let _ = write!(key, "{}", date.format(DATE_FORMAT));
            if actual.contains(&key) {
                on_rule += 1;
            } else if windows.iter().any(|w| (w.from..=w.to).contains(&date)) {
                out.push(format!("{key}T{start_time}"));
            }
        }
        if on_rule < actual.len() {
            return Vec::new();
        }
        out
    }
}

impl GraphCoordinator<'_> {
    pub fn expand_series(
        &self,
        calendar_id: &str,
        series_masters: &[String],
        existing: &HashMap<String, LocalId>,
        windows: &[ExceptionWindow; 2],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let (exceptions, exceptions_listed) =
            self.fetch_exceptions(calendar_id, windows, counts)?;
        let (occurrences, occurrences_listed) = match exceptions_listed {
            Enumerated::Complete => self.fetch_occurrences(calendar_id, windows, counts)?,
            Enumerated::Partial => (HashMap::new(), Enumerated::Partial),
        };
        let deletions_known = occurrences_listed == Enumerated::Complete;
        let decidable = ExceptionWindow::decidable(*windows);
        let mut by_master: HashMap<&str, Vec<&ConvertedEvent>> = HashMap::new();
        for exception in &exceptions {
            if let Some(master) = exception.series_master_id.as_deref() {
                by_master.entry(master).or_default().push(exception);
            }
        }

        let conn = self.store.connection();
        let known = self.known(ObjectType::CalendarEvent)?;
        for master_id in series_masters {
            let Some(&local_id) = known.get(master_id) else {
                continue;
            };
            let Ok(Some(stored)) = conn
                .query_row(
                    "SELECT data FROM calendar_events WHERE id = ?1",
                    params![local_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
            else {
                continue;
            };
            let Ok(data) = serde_json::from_str::<Value>(&stored) else {
                continue;
            };
            let mut card = MasterCard::new(data);
            let master_exceptions = by_master
                .get(master_id.as_str())
                .map_or(&[][..], Vec::as_slice);
            for exception in master_exceptions {
                if let Some(raw) = exception.original_start.as_deref() {
                    let key = card.key(raw, exception.zone.as_deref());
                    card.set_override(key, OverridePatch::from_event(&exception.data));
                }
            }
            if deletions_known {
                let master_occurrences = occurrences
                    .get(master_id.as_str())
                    .map_or(&[][..], Vec::as_slice);
                let cancelled =
                    card.cancelled_keys(master_occurrences, master_exceptions, &decidable);
                card.exclude(cancelled);
            }

            if card.changed {
                conn.execute(
                    "UPDATE calendar_events SET data = ?1 WHERE id = ?2",
                    params![card.data.to_string(), local_id],
                )?;
                if existing.contains_key(master_id) {
                    Upserted::Changed.count(counts);
                }
            }
        }
        Ok(())
    }

    fn fetch_exceptions(
        &self,
        calendar_id: &str,
        windows: &[ExceptionWindow],
        counts: &mut TypeCounts,
    ) -> Result<(Vec<ConvertedEvent>, Enumerated), Error> {
        let mut out = Vec::new();
        let mut listed = Enumerated::Complete;
        let mut seen: HashSet<String> = HashSet::new();
        for window in windows {
            let (from, to) = window.bounds();
            let url = self
                .endpoints
                .calendar_exceptions(calendar_id, &from, &to, self.top);
            let mut values = Vec::new();
            match self
                .client
                .collect_values_into(&url, &[PREFER_TIMEZONE_UTC], &mut values)
            {
                Ok(()) => {}
                Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(e) => {
                    counts.failed += 1;
                    listed = Enumerated::Partial;
                    self.options.logger.warn(format_args!(
                        "calendar {calendar_id}: exception lookup {from}..{to} failed: {e}; \
                         deleted occurrences cannot be detected for this calendar"
                    ));
                    if !matches!(e, GraphError::Malformed(_)) {
                        continue;
                    }
                }
            }
            self.options.logger.progress(format_args!(
                "Calendar {calendar_id}: {} in {from}..{to}",
                Counted::new(values.len() as u64, "exception", "exceptions")
            ));
            for raw in values {
                let Some(exception_id) = raw.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if !seen.insert(exception_id.to_owned()) {
                    continue;
                }
                match GraphEvent(&raw).convert(None) {
                    Ok(mut converted) => {
                        converted.original_start = converted
                            .original_start
                            .map(|raw| ResponseTime(&raw).in_utc());
                        out.push(converted);
                    }
                    Err(e) => {
                        counts.failed += 1;
                        self.options.logger.warn(format_args!(
                            "exception {exception_id} could not be converted: {e}"
                        ));
                    }
                }
            }
        }
        Ok((out, listed))
    }

    fn fetch_occurrences(
        &self,
        calendar_id: &str,
        windows: &[ExceptionWindow],
        counts: &mut TypeCounts,
    ) -> Result<(HashMap<String, Vec<Occurrence>>, Enumerated), Error> {
        let mut out: HashMap<String, Vec<Occurrence>> = HashMap::new();
        let mut listed = Enumerated::Complete;
        for window in windows {
            let (from, to) = window.bounds();
            let url = self
                .endpoints
                .calendar_occurrences(calendar_id, &from, &to, self.top);
            let values = match self.client.collect_all_values(&url, &[PREFER_TIMEZONE_UTC]) {
                Ok(values) => values,
                Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(e) => {
                    counts.failed += 1;
                    listed = Enumerated::Partial;
                    self.options.logger.warn(format_args!(
                        "calendar {calendar_id}: occurrence sweep {from}..{to} failed: {e}; \
                         deleted occurrences cannot be detected for this calendar"
                    ));
                    continue;
                }
            };
            for raw in values {
                let Some(master) = raw.get("seriesMasterId").and_then(Value::as_str) else {
                    continue;
                };
                let Some(start) = raw
                    .get("start")
                    .and_then(|s| s.get("dateTime"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let zone = raw
                    .get("originalStartTimeZone")
                    .and_then(Value::as_str)
                    .and_then(|z| ZoneId(z).iana());
                out.entry(master.to_owned()).or_default().push(Occurrence {
                    start: ResponseTime(start).in_utc(),
                    zone,
                });
            }
        }
        Ok((out, listed))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/graph/series/tests.rs"]
mod tests;
