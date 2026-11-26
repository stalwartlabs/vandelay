/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Display, Formatter, Write};

use maud::{Markup, html};
use time::{OffsetDateTime, UtcOffset};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::{Datum, SummaryRow};

use crate::render::RenderCtx;
use crate::render::icon::Icon;

const ABSENT: &str = "-";
const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
const KIB: u64 = 1024;
const THOUSAND: u64 = 1000;
const SECS_PER_MINUTE: u64 = 60;
const SECS_PER_HOUR: u64 = 3600;
const SECS_PER_DAY: u64 = 86_400;

pub fn render(rc: &RenderCtx<'_>, rows: &[SummaryRow]) -> Markup {
    html! {
        section class="tile summary" aria-label=(rc.text(Msg::UiSummary)) {
            dl class="summary-list" {
                @for row in rows {
                    div class=(if wide(&row.value) { "summary-row wide" } else { "summary-row" }) {
                        dt { span class="stat-icon" { (icon(&row.value)) } (rc.text(row.label)) }
                        dd { (datum(rc, &row.value)) }
                    }
                }
            }
        }
    }
}

fn wide(value: &Datum) -> bool {
    match value {
        Datum::Text(_) | Datum::Time(_) => true,
        Datum::Msg { args, .. } => !args.is_empty(),
        _ => false,
    }
}

const fn icon(value: &Datum) -> Icon {
    match value {
        Datum::Count(_) => Icon::Hash,
        Datum::Bytes(_) => Icon::Database,
        Datum::Seconds(_) | Datum::Time(_) => Icon::Clock,
        Datum::Text(_) | Datum::Msg { .. } | Datum::Absent => Icon::Activity,
    }
}

pub fn datum(rc: &RenderCtx<'_>, value: &Datum) -> Markup {
    match value {
        Datum::Text(text) => html! { (text) },
        Datum::Msg { msg, args } => html! { (rc.msg(*msg, args)) },
        Datum::Absent => html! { (ABSENT) },
        Datum::Time(at) => html! {
            time datetime=(Stamp { at, form: TimeForm::Machine }) {
                (Stamp { at, form: TimeForm::Human })
            }
        },
        Datum::Count(n) => html! { (Count(*n)) },
        Datum::Bytes(n) => html! { (Bytes(*n)) },
        Datum::Seconds(n) => html! { (Seconds(*n)) },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Count(pub u64);

impl Display for Count {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let Count(n) = *self;
        match n < THOUSAND {
            true => write!(f, "{n}"),
            false => write!(f, "{},{:03}", Count(n / THOUSAND), n % THOUSAND),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bytes(pub u64);

impl Display for Bytes {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let Bytes(n) = *self;
        if n < KIB {
            return write!(f, "{n} B");
        }
        let [first, rest @ ..] = UNITS;
        let (mut whole, mut fraction, mut unit) = (n / KIB, n % KIB, first);
        for next in rest {
            if whole < KIB {
                break;
            }
            fraction = whole % KIB;
            whole /= KIB;
            unit = next;
        }
        write!(f, "{whole}.{} {unit}", fraction * 10 / KIB)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seconds(pub u64);

impl Display for Seconds {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let Seconds(n) = *self;
        let (days, rest) = (n / SECS_PER_DAY, n % SECS_PER_DAY);
        let (hours, rest) = (rest / SECS_PER_HOUR, rest % SECS_PER_HOUR);
        let (minutes, seconds) = (rest / SECS_PER_MINUTE, rest % SECS_PER_MINUTE);
        let parts = [(days, 'd'), (hours, 'h'), (minutes, 'm'), (seconds, 's')];
        let mut first = true;
        for (value, unit) in parts {
            if value == 0 && !(first && unit == 's') {
                continue;
            }
            if !first {
                f.write_char(' ')?;
            }
            write!(f, "{value}{unit}")?;
            first = false;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeForm {
    Machine,
    Human,
}

#[derive(Debug, Clone, Copy)]
struct Stamp<'a> {
    at: &'a OffsetDateTime,
    form: TimeForm,
}

impl Display for Stamp<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let at = self.at.to_offset(UtcOffset::UTC);
        let (year, month, day) = (at.year(), u8::from(at.month()), at.day());
        let (hour, minute, second) = (at.hour(), at.minute(), at.second());
        match self.form {
            TimeForm::Machine => write!(
                f,
                "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
            ),
            TimeForm::Human => write!(f, "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC"),
        }
    }
}
