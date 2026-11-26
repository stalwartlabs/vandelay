/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::Plan;
use super::directory::{Account, Mailbox};
use super::rng::{Rng, Stream};
use super::spool::{Buffers, create_dir, write_file};
use crate::error::ConnectError;

const CALENDAR: &str = "calendar";
const CONTACTS: &str = "contacts";
const PROPS: &str = ".Radicale.props";
const CALENDAR_PROPS: &[u8] = br#"{"tag":"VCALENDAR","D:displayname":"Calendar"}"#;
const CONTACTS_PROPS: &[u8] = br#"{"tag":"VADDRESSBOOK","D:displayname":"Contacts"}"#;
const MIN_EVENTS: u64 = 3;
const MAX_EVENTS: u64 = 10;
const MIN_CONTACTS: u64 = 3;
const MAX_CONTACTS: u64 = 15;
const EVENT_BASE: i64 = 1_704_067_200;
const EVENT_SPAN_SECS: u64 = 365 * 86_400;
const STEP_SECS: i64 = 86_400;
const HOUR_SECS: i64 = 3600;
const SUMMARIES: &[&str] = &["Team meeting", "Review", "Lunch", "Planning", "Réunion"];

impl Account {
    pub(super) fn has_groupware(&self, plan: &Plan) -> bool {
        matches!(self.mailbox, Mailbox::User(_))
            && Rng::new(plan.seed, Stream::Groupware, &[self.ordinal]).chance(plan.groupware)
    }

    pub(super) fn write_groupware(
        &self,
        plan: &Plan,
        root: &Path,
        buffers: &mut Buffers,
    ) -> Result<(u64, u64), ConnectError> {
        let mut rng = Rng::new(plan.seed, Stream::Groupware, &[self.ordinal, 1]);
        let events = rng.between(MIN_EVENTS, MAX_EVENTS) + u64::from(plan.epoch);
        let contacts = rng.between(MIN_CONTACTS, MAX_CONTACTS);
        let (name, path, body) = buffers.parts();
        let mut bytes = 0;
        let calendar = root.join(CALENDAR);
        create_dir(&calendar)?;
        write_file(&calendar.join(PROPS), CALENDAR_PROPS)?;
        for event in 0..events {
            let mut item = Rng::new(plan.seed, Stream::Groupware, &[self.ordinal, 2, event]);
            let start = EVENT_BASE
                + i64::try_from(item.below(EVENT_SPAN_SECS)).unwrap_or(0) / HOUR_SECS * HOUR_SECS
                + i64::try_from(event).unwrap_or(0) * STEP_SECS;
            body.clear();
            let _ = write!(
                body,
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//vandelay//synthetic//EN\r\n\
                 BEGIN:VEVENT\r\nUID:e{event}.a{}.s{}@synthetic.test\r\nDTSTAMP:20240101T000000Z\r\n\
                 DTSTART:",
                self.ordinal, plan.seed
            );
            stamp(body, start);
            body.extend_from_slice(b"\r\nDTEND:");
            stamp(body, start + HOUR_SECS);
            let _ = write!(
                body,
                "\r\nSUMMARY:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
                item.pick(SUMMARIES).copied().unwrap_or_default()
            );
            item_path(path, &calendar, name, "e", event, ".ics");
            write_file(path, body)?;
            bytes += body.len() as u64;
        }
        let book = root.join(CONTACTS);
        create_dir(&book)?;
        write_file(&book.join(PROPS), CONTACTS_PROPS)?;
        for contact in 0..contacts {
            body.clear();
            let _ = write!(
                body,
                "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:c{contact}.a{0}.s{1}@synthetic.test\r\n\
                 FN:Contact {contact} of {0}\r\nEMAIL:contact{contact}.a{0}@external.example\r\n\
                 END:VCARD\r\n",
                self.ordinal, plan.seed
            );
            item_path(path, &book, name, "c", contact, ".vcf");
            write_file(path, body)?;
            bytes += body.len() as u64;
        }
        Ok((events + contacts, bytes))
    }
}

fn item_path(
    path: &mut PathBuf,
    collection: &Path,
    name: &mut String,
    prefix: &str,
    index: u64,
    suffix: &str,
) {
    name.clear();
    let _ = write!(name, "{prefix}{index}{suffix}");
    path.clear();
    path.push(collection);
    path.push(&*name);
}

fn stamp(out: &mut Vec<u8>, unix: i64) {
    let Ok(at) = OffsetDateTime::from_unix_timestamp(unix) else {
        return;
    };
    let _ = write!(
        out,
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    );
}
