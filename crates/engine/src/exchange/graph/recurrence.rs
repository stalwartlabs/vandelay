/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde_json::{Map, Value, json};

use crate::exchange::date::WireDate;
use crate::exchange::graph::error::GraphError;
use crate::exchange::vocab::{DayToken, Ordinal, WeekdayName};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternKind {
    Daily,
    Weekly,
    AbsoluteMonthly,
    RelativeMonthly,
    AbsoluteYearly,
    RelativeYearly,
}

impl PatternKind {
    pub fn parse(value: &str) -> Option<PatternKind> {
        hashify::map!(
            value.as_bytes(),
            PatternKind,
            "daily" => PatternKind::Daily,
            "weekly" => PatternKind::Weekly,
            "absoluteMonthly" => PatternKind::AbsoluteMonthly,
            "relativeMonthly" => PatternKind::RelativeMonthly,
            "absoluteYearly" => PatternKind::AbsoluteYearly,
            "relativeYearly" => PatternKind::RelativeYearly,
        )
        .copied()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PatternKind::Daily => "daily",
            PatternKind::Weekly => "weekly",
            PatternKind::AbsoluteMonthly => "absoluteMonthly",
            PatternKind::RelativeMonthly => "relativeMonthly",
            PatternKind::AbsoluteYearly => "absoluteYearly",
            PatternKind::RelativeYearly => "relativeYearly",
        }
    }

    fn frequency(self) -> &'static str {
        match self {
            PatternKind::Daily => "daily",
            PatternKind::Weekly => "weekly",
            PatternKind::AbsoluteMonthly | PatternKind::RelativeMonthly => "monthly",
            PatternKind::AbsoluteYearly | PatternKind::RelativeYearly => "yearly",
        }
    }

    fn is_relative(self) -> bool {
        matches!(
            self,
            PatternKind::RelativeMonthly | PatternKind::RelativeYearly
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeKind {
    EndDate,
    Numbered,
    NoEnd,
}

impl RangeKind {
    pub fn parse(value: &str) -> RangeKind {
        hashify::map!(
            value.as_bytes(),
            RangeKind,
            "endDate" => RangeKind::EndDate,
            "numbered" => RangeKind::Numbered,
        )
        .copied()
        .unwrap_or(RangeKind::NoEnd)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GraphRecurrence<'a>(pub &'a Value);

impl GraphRecurrence<'_> {
    pub fn to_rule(self) -> Result<Value, GraphError> {
        self.to_rule_map().map(Value::Object)
    }

    pub fn to_rule_map(self) -> Result<Map<String, Value>, GraphError> {
        let pattern = self
            .0
            .get("pattern")
            .ok_or_else(|| GraphError::Malformed("recurrence.pattern missing".to_owned()))?;
        let range = self
            .0
            .get("range")
            .ok_or_else(|| GraphError::Malformed("recurrence.range missing".to_owned()))?;
        let kind = pattern
            .get("type")
            .and_then(Value::as_str)
            .and_then(PatternKind::parse);

        let mut rule = Map::new();
        rule.insert("@type".to_owned(), Value::from("RecurrenceRule"));
        rule.insert(
            "frequency".to_owned(),
            Value::from(kind.map_or("daily", PatternKind::frequency)),
        );

        if let Some(interval) = pattern.get("interval").and_then(Value::as_u64)
            && interval != 1
        {
            rule.insert("interval".to_owned(), Value::from(interval));
        }

        if let Some(day) = GraphRecurrence::weekday(pattern.get("firstDayOfWeek")) {
            rule.insert("firstDayOfWeek".to_owned(), Value::from(day.as_str()));
        }

        if let Some(days) = pattern.get("daysOfWeek").and_then(Value::as_array) {
            let by_day: Vec<Value> = days
                .iter()
                .filter_map(|d| GraphRecurrence::weekday(Some(d)))
                .map(|d| json!({"@type": "NDay", "day": d.as_str()}))
                .collect();
            if !by_day.is_empty() {
                rule.insert("byDay".to_owned(), Value::Array(by_day));
            }
        }

        if let Some(dom) = pattern.get("dayOfMonth").and_then(Value::as_i64)
            && dom != 0
        {
            rule.insert("byMonthDay".to_owned(), json!([dom]));
        }

        if let Some(month) = pattern.get("month").and_then(Value::as_i64)
            && month != 0
        {
            rule.insert("byMonth".to_owned(), json!([month.to_string()]));
        }

        if kind.is_some_and(PatternKind::is_relative)
            && let Some(ordinal) = pattern
                .get("index")
                .and_then(Value::as_str)
                .and_then(Ordinal::parse)
        {
            rule.insert(
                "bySetPosition".to_owned(),
                json!([i64::from(ordinal.position())]),
            );
        }

        let range_kind = range
            .get("type")
            .and_then(Value::as_str)
            .map_or(RangeKind::NoEnd, RangeKind::parse);
        match range_kind {
            RangeKind::EndDate => {
                if let Some(local) = range
                    .get("endDate")
                    .and_then(Value::as_str)
                    .map(WireDate)
                    .filter(|end| !end.is_outlook_no_date())
                    .and_then(WireDate::recurrence_until)
                {
                    rule.insert("until".to_owned(), Value::from(local));
                }
            }
            RangeKind::Numbered => {
                if let Some(count) = range.get("numberOfOccurrences").and_then(Value::as_u64) {
                    rule.insert("count".to_owned(), Value::from(count));
                }
            }
            RangeKind::NoEnd => {}
        }

        Ok(rule)
    }

    fn weekday(name: Option<&Value>) -> Option<DayToken> {
        name.and_then(Value::as_str)
            .and_then(|n| WeekdayName(n).parse())
            .map(DayToken)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/graph/recurrence/tests.rs"]
mod tests;
