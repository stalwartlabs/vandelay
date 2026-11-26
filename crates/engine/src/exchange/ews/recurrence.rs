/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde_json::{Map, Value, json};

use crate::exchange::date::WireDate;
use crate::exchange::ews::parse::{RawRecurrence, RecurrencePattern, RecurrenceRange};
use crate::exchange::vocab::{MonthName, Ordinal};

type DaySet = &'static [&'static str];

impl RawRecurrence {
    pub fn to_jscalendar(&self) -> Option<Value> {
        let mut rule: Map<String, Value> = Map::new();
        match self.pattern.as_ref()? {
            RecurrencePattern::Daily { interval } => {
                RawRecurrence::frequency(&mut rule, "daily", Some(*interval));
            }
            RecurrencePattern::Weekly {
                interval,
                days_of_week,
            } => {
                RawRecurrence::frequency(&mut rule, "weekly", Some(*interval));
                let days: Vec<Value> = days_of_week
                    .iter()
                    .filter_map(|d| RawRecurrence::expand_day(d))
                    .flat_map(|slice| slice.iter().map(|t| json!({"day": t})))
                    .collect();
                if !days.is_empty() {
                    rule.insert("byDay".to_owned(), Value::Array(days));
                }
            }
            RecurrencePattern::AbsoluteMonthly {
                interval,
                day_of_month,
            } => {
                RawRecurrence::frequency(&mut rule, "monthly", Some(*interval));
                rule.insert("byMonthDay".to_owned(), json!([*day_of_month]));
            }
            RecurrencePattern::RelativeMonthly {
                interval,
                day_of_week_index,
                days_of_week,
            } => {
                RawRecurrence::frequency(&mut rule, "monthly", Some(*interval));
                RawRecurrence::insert_relative_by_day(&mut rule, days_of_week, day_of_week_index);
            }
            RecurrencePattern::AbsoluteYearly {
                month,
                day_of_month,
            } => {
                RawRecurrence::frequency(&mut rule, "yearly", None);
                RawRecurrence::insert_month(&mut rule, month);
                rule.insert("byMonthDay".to_owned(), json!([*day_of_month]));
            }
            RecurrencePattern::RelativeYearly {
                month,
                day_of_week_index,
                days_of_week,
            } => {
                RawRecurrence::frequency(&mut rule, "yearly", None);
                RawRecurrence::insert_month(&mut rule, month);
                RawRecurrence::insert_relative_by_day(&mut rule, days_of_week, day_of_week_index);
            }
        }
        match self.range.as_ref() {
            Some(RecurrenceRange::NoEnd { .. }) | None => {}
            Some(RecurrenceRange::EndDate { end_date, .. }) => {
                if let Some(local) = WireDate(end_date).recurrence_until() {
                    rule.insert("until".to_owned(), Value::String(local));
                }
            }
            Some(RecurrenceRange::Numbered {
                number_of_occurrences,
                ..
            }) => {
                rule.insert("count".to_owned(), Value::from(*number_of_occurrences));
            }
        }
        Some(Value::Object(rule))
    }

    fn frequency(rule: &mut Map<String, Value>, frequency: &str, interval: Option<u32>) {
        rule.insert("frequency".to_owned(), Value::from(frequency));
        if let Some(interval) = interval.filter(|i| *i > 1) {
            rule.insert("interval".to_owned(), Value::from(interval));
        }
    }

    fn insert_month(rule: &mut Map<String, Value>, month: &str) {
        if let Some(n) = MonthName(month).number() {
            rule.insert("byMonth".to_owned(), json!([n.to_string()]));
        }
    }

    fn expand_day(day: &str) -> Option<DaySet> {
        hashify::map_ignore_case!(
            day.as_bytes(),
            DaySet,
            "monday" => &["mo"],
            "mo" => &["mo"],
            "tuesday" => &["tu"],
            "tu" => &["tu"],
            "wednesday" => &["we"],
            "we" => &["we"],
            "thursday" => &["th"],
            "th" => &["th"],
            "friday" => &["fr"],
            "fr" => &["fr"],
            "saturday" => &["sa"],
            "sa" => &["sa"],
            "sunday" => &["su"],
            "su" => &["su"],
            "day" => &["mo", "tu", "we", "th", "fr", "sa", "su"],
            "weekday" => &["mo", "tu", "we", "th", "fr"],
            "weekendday" => &["sa", "su"],
        )
        .copied()
    }

    fn insert_relative_by_day(rule: &mut Map<String, Value>, days_of_week: &[String], index: &str) {
        let nth = Ordinal::parse_exact(index).map(Ordinal::position);
        let mut days: Vec<&'static str> = Vec::new();
        let mut is_set = false;
        for slice in days_of_week
            .iter()
            .filter_map(|d| RawRecurrence::expand_day(d))
        {
            is_set |= slice.len() > 1;
            for &token in slice {
                if !days.contains(&token) {
                    days.push(token);
                }
            }
        }
        if days.is_empty() {
            return;
        }
        if is_set {
            let by_day = days.iter().map(|t| json!({"day": t})).collect();
            rule.insert("byDay".to_owned(), Value::Array(by_day));
            if let Some(n) = nth {
                rule.insert("bySetPosition".to_owned(), json!([n]));
            }
            return;
        }
        let by_day = {
            days.iter()
                .map(|t| {
                    let mut o = Map::new();
                    o.insert("day".to_owned(), Value::from(*t));
                    if let Some(n) = nth {
                        o.insert("nthOfPeriod".to_owned(), Value::from(n));
                    }
                    Value::Object(o)
                })
                .collect()
        };
        rule.insert("byDay".to_owned(), Value::Array(by_day));
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/ews/recurrence/tests.rs"]
mod tests;
