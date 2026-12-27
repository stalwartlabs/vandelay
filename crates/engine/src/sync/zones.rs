/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use calcard::common::PartialDateTime;
use calcard::common::timezone::Tz as CalcardTz;
use calcard::icalendar::{
    ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarEntry, ICalendarFrequency,
    ICalendarParameterName, ICalendarParameterValue, ICalendarPeriod, ICalendarProperty,
    ICalendarRecurrenceRule, ICalendarValue,
};
use chrono::{
    Datelike, Days, Months, NaiveDate, NaiveDateTime, Offset, TimeDelta, TimeZone, Weekday,
};
use chrono_tz::Tz;

use crate::exchange::tz::WINDOWS_ZONES;
use crate::logging::{Grouped, Logger};

const LAST_OF_MONTH: i16 = -1;
const LAST_CHECKED_YEAR: i32 = 2037;
const MAX_ZONES: usize = 32;
const MAX_NAME_CHARS: usize = 80;

pub(super) trait SourceZones {
    fn adopt_iana_zones(&mut self, undefined: &mut UndefinedZones);
    fn items_in(&self, id: &str) -> u64;
}

trait SourceDates {
    fn source_zone(&self) -> Option<&str>;
    fn dates(&self) -> impl Iterator<Item = &PartialDateTime>;
    fn until(&self) -> Option<&PartialDateTime>;
}

#[derive(Default)]
pub struct UndefinedZones {
    zones: Vec<UndefinedZone>,
    has_more: bool,
}

struct UndefinedZone {
    name: Box<str>,
    events: u64,
}

struct ZoneRules(Vec<Observance>);

struct Observance {
    start: NaiveDateTime,
    from: i32,
    to: i32,
    rule: Option<YearlyRule>,
}

struct YearlyRule {
    month: u32,
    week: i16,
    weekday: Weekday,
    until: Option<NaiveDateTime>,
}

struct Onset {
    at: NaiveDateTime,
    from: i32,
    to: i32,
}

impl SourceZones for ICalendar {
    fn adopt_iana_zones(&mut self, undefined: &mut UndefinedZones) {
        let mut seen = HashSet::new();
        let mut names: Vec<(String, Option<String>)> = Vec::new();
        let unknown = self
            .components
            .iter()
            .flat_map(|component| &component.entries)
            .filter_map(ICalendarEntry::source_zone)
            .filter(|id| seen.insert(*id) && CalcardTz::from_str(id).is_err());
        for (index, id) in unknown.enumerate() {
            if index == MAX_ZONES {
                undefined.has_more = true;
                break;
            }
            let name = ZoneRules::iana_name(self, id);
            if name.is_none() {
                undefined.add(id, self.items_in(id));
            }
            names.push((id.to_owned(), name));
        }
        if names.iter().all(|(_, name)| name.is_none()) {
            return;
        }

        for param in self
            .components
            .iter_mut()
            .filter(|component| {
                component
                    .property(&ICalendarProperty::Dtstart)
                    .and_then(ICalendarEntry::source_zone)
                    .is_none_or(|start| {
                        !names.iter().any(|(id, name)| id == start && name.is_none())
                    })
            })
            .flat_map(|component| &mut component.entries)
            .filter(|entry| entry.source_zone().is_some())
            .flat_map(|entry| &mut entry.params)
            .filter(|param| param.name == ICalendarParameterName::Tzid)
        {
            if let ICalendarParameterValue::Text(value) = &mut param.value
                && let Some((_, Some(name))) = names.iter().find(|(id, _)| id == value)
            {
                value.clone_from(name);
            }
        }
    }

    fn items_in(&self, id: &str) -> u64 {
        let items = self
            .components
            .iter()
            .filter(|component| {
                component
                    .property(&ICalendarProperty::RecurrenceId)
                    .is_none()
                    && component
                        .entries
                        .iter()
                        .any(|entry| entry.source_zone() == Some(id))
            })
            .count();
        items.max(1) as u64
    }
}

impl SourceDates for ICalendarEntry {
    fn source_zone(&self) -> Option<&str> {
        let id = self.tz_id()?;
        let mut dates = self.dates().peekable();
        dates.peek()?;
        dates
            .all(|date| date.hour.is_some() && date.tz_hour.is_none())
            .then_some(id)
    }

    fn dates(&self) -> impl Iterator<Item = &PartialDateTime> {
        self.values
            .iter()
            .flat_map(|value| match value {
                ICalendarValue::PartialDateTime(date) => [Some(date.as_ref()), None],
                ICalendarValue::Period(ICalendarPeriod::Range { start, end }) => {
                    [Some(start), Some(end)]
                }
                ICalendarValue::Period(ICalendarPeriod::Duration { start, .. }) => {
                    [Some(start), None]
                }
                _ => [None, None],
            })
            .flatten()
    }

    fn until(&self) -> Option<&PartialDateTime> {
        match self.values.first()? {
            ICalendarValue::RecurrenceRule(rule) => rule.until.as_ref(),
            _ => None,
        }
    }
}

impl UndefinedZones {
    fn add(&mut self, name: &str, events: u64) {
        if let Some(zone) = self.zones.iter_mut().find(|zone| *zone.name == *name) {
            zone.events += events;
        } else if self.zones.len() < MAX_ZONES {
            self.zones.push(UndefinedZone {
                name: name.into(),
                events,
            });
        } else {
            self.has_more = true;
        }
    }

    pub fn warn(&self, logger: &Logger, calendar: impl fmt::Display) {
        for zone in &self.zones {
            let end = zone
                .name
                .char_indices()
                .nth(MAX_NAME_CHARS)
                .map_or(zone.name.len(), |(end, _)| end);
            logger.warn(format_args!(
                "{calendar}: time zone {:?} could not be matched to a known one; its times in {} calendar item(s) are kept as local times",
                zone.name.get(..end).unwrap_or_default(),
                Grouped(zone.events)
            ));
        }
        if self.has_more {
            logger.warn(format_args!(
                "{calendar}: more than {MAX_ZONES} unknown time zone names; the others are not listed and may not have been matched"
            ));
        }
    }
}

impl ZoneRules {
    fn iana_name(ical: &ICalendar, id: &str) -> Option<String> {
        let definition = ical.timezones().find(|component| {
            component
                .property(&ICalendarProperty::Tzid)
                .and_then(|entry| entry.values.first())
                .and_then(ICalendarValue::as_text)
                == Some(id)
        })?;
        if let Some((_, tz)) = definition.timezone() {
            return tz.name().map(|name| name.into_owned());
        }
        let dates = || {
            ical.components
                .iter()
                .flat_map(|component| &component.entries)
                .filter(|entry| entry.source_zone() == Some(id))
                .flat_map(ICalendarEntry::dates)
        };
        let year = dates().filter_map(|date| date.year).max()?;
        let tz =
            ZoneRules::parse(ical, definition)?.matching(i32::from(year).min(LAST_CHECKED_YEAR))?;
        let bare_dates = ical
            .components
            .iter()
            .filter(|component| {
                component
                    .entries
                    .iter()
                    .any(|entry| entry.source_zone() == Some(id))
            })
            .flat_map(|component| &component.entries)
            .filter(|entry| entry.tz_id().is_none())
            .flat_map(|entry| entry.dates().chain(entry.until()))
            .filter(|date| date.tz_hour.is_none());
        dates()
            .chain(bare_dates)
            .filter_map(PartialDateTime::to_date_time)
            .all(|date| tz.from_local_datetime(&date.date_time).single().is_some())
            .then(|| tz.name().to_owned())
    }

    fn parse(ical: &ICalendar, definition: &ICalendarComponent) -> Option<Self> {
        definition
            .component_ids
            .iter()
            .filter_map(|id| ical.component_by_id(*id))
            .filter(|component| {
                matches!(
                    component.component_type,
                    ICalendarComponentType::Standard | ICalendarComponentType::Daylight
                )
            })
            .map(Observance::parse)
            .collect::<Option<Vec<_>>>()
            .map(ZoneRules)
    }

    fn matching(&self, year: i32) -> Option<Tz> {
        let mut onsets = self
            .0
            .iter()
            .filter_map(|observance| observance.onset_in(year))
            .collect::<Vec<_>>();
        onsets.sort_unstable_by_key(|onset| onset.at);
        let before = match onsets.first() {
            Some(first) => first.from,
            None => {
                self.0
                    .iter()
                    .filter_map(|observance| observance.last_onset_before(year))
                    .max_by_key(|onset| onset.at)?
                    .to
            }
        };
        WINDOWS_ZONES
            .iter()
            .filter_map(|name| Tz::from_str(name).ok())
            .find(|tz| Onset::agree(&onsets, before, *tz, year))
    }
}

impl Onset {
    fn agree(onsets: &[Onset], before: i32, tz: Tz, year: i32) -> bool {
        let offset_at =
            |at: NaiveDateTime| tz.offset_from_utc_datetime(&at).fix().local_minus_utc();
        onsets.iter().all(|onset| {
            offset_at(onset.at) == onset.to
                && offset_at(onset.at - TimeDelta::seconds(1)) == onset.from
        }) && (1..=12)
            .filter_map(|month| NaiveDate::from_ymd_opt(year, month, 15)?.and_hms_opt(0, 0, 0))
            .all(|at| {
                let expected = onsets
                    .iter()
                    .take_while(|onset| onset.at <= at)
                    .last()
                    .map_or(before, |onset| onset.to);
                offset_at(at) == expected
            })
    }
}

impl Observance {
    fn parse(component: &ICalendarComponent) -> Option<Self> {
        if component.property(&ICalendarProperty::Rdate).is_some() {
            return None;
        }
        let date = |name| match component.property(&name)?.values.first()? {
            ICalendarValue::PartialDateTime(date) => Some(date.as_ref()),
            _ => None,
        };
        let offset = |date: &PartialDateTime| {
            let seconds = i32::from(date.tz_hour?) * 3600 + i32::from(date.tz_minute?) * 60;
            Some(if date.tz_minus { -seconds } else { seconds })
        };
        let from = offset(date(ICalendarProperty::Tzoffsetfrom)?)?;
        let rule = match component.property(&ICalendarProperty::Rrule) {
            Some(entry) => match entry.values.first()? {
                ICalendarValue::RecurrenceRule(rule) => Some(YearlyRule::parse(rule, from)?),
                _ => return None,
            },
            None => None,
        };
        Some(Observance {
            start: date(ICalendarProperty::Dtstart)?.to_date_time()?.date_time,
            from,
            to: offset(date(ICalendarProperty::Tzoffsetto)?)?,
            rule,
        })
    }

    fn onset_in(&self, year: i32) -> Option<Onset> {
        let start_year = self.start.year();
        match &self.rule {
            Some(rule) if start_year < year => self
                .onset(rule.date_in(year)?.and_time(self.start.time()))
                .filter(|onset| rule.until.is_none_or(|until| onset.at <= until)),
            _ if start_year == year => self.onset(self.start),
            _ => None,
        }
    }

    fn last_onset_before(&self, year: i32) -> Option<Onset> {
        let last = self
            .rule
            .as_ref()
            .and_then(|rule| rule.until)
            .map_or(year - 1, |until| until.year().min(year - 1));
        if self.start.year() > last {
            return (self.start.year() < year)
                .then(|| self.onset(self.start))
                .flatten();
        }
        self.onset_in(last)
            .or_else(|| self.onset_in(last - 1))
            .or_else(|| self.onset(self.start))
    }

    fn onset(&self, local: NaiveDateTime) -> Option<Onset> {
        Some(Onset {
            at: local.checked_sub_signed(TimeDelta::seconds(i64::from(self.from)))?,
            from: self.from,
            to: self.to,
        })
    }
}

impl YearlyRule {
    fn parse(rule: &ICalendarRecurrenceRule, from: i32) -> Option<Self> {
        let ([day], [month]) = (rule.byday.as_slice(), rule.bymonth.as_slice()) else {
            return None;
        };
        let is_plain = rule.freq == ICalendarFrequency::Yearly
            && rule.interval.unwrap_or(1) == 1
            && rule.count.is_none()
            && rule.rscale.is_none()
            && rule.skip.is_none()
            && rule.bysecond.is_empty()
            && rule.byminute.is_empty()
            && rule.byhour.is_empty()
            && rule.bymonthday.is_empty()
            && rule.byyearday.is_empty()
            && rule.byweekno.is_empty()
            && rule.bysetpos.is_empty();
        if !is_plain {
            return None;
        }
        let week = day
            .ordwk
            .filter(|week| *week == LAST_OF_MONTH || (1..=4).contains(week))?;
        let until = match &rule.until {
            Some(until) => {
                until.hour?;
                let until = until.to_date_time()?;
                let offset = until.offset.map_or(from, |offset| offset.local_minus_utc());
                Some(
                    until
                        .date_time
                        .checked_sub_signed(TimeDelta::seconds(i64::from(offset)))?,
                )
            }
            None => None,
        };
        Some(YearlyRule {
            month: u32::from(month.month()),
            week,
            weekday: day.weekday.into(),
            until,
        })
    }

    fn date_in(&self, year: i32) -> Option<NaiveDate> {
        if self.week == LAST_OF_MONTH {
            let last = NaiveDate::from_ymd_opt(year, self.month, 1)?
                .checked_add_months(Months::new(1))?
                .pred_opt()?;
            let back = last.weekday().days_since(self.weekday);
            return last.checked_sub_days(Days::new(u64::from(back)));
        }
        NaiveDate::from_weekday_of_month_opt(
            year,
            self.month,
            self.weekday,
            u8::try_from(self.week).ok()?,
        )
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/zones/tests.rs"]
mod tests;
