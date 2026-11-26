/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::Write as _;

use super::ical::{Param, Raw, Text};
use super::wire::{Date, Person, Typed};

const CRLF: &str = "\r\n";

#[derive(Clone, Copy)]
enum Value {
    Text,
    Uri,
}
const STARRED_GROUP: &str = "contactGroups/starred";
const STARRED: &str = "Starred";

pub struct Card<'p> {
    pub person: &'p Person,
    pub uid: &'p str,
    pub groups: &'p HashMap<Box<str>, Box<str>>,
}

impl Card<'_> {
    pub fn render(&self, out: &mut String) {
        let person = self.person;
        out.push_str("BEGIN:VCARD\r\nVERSION:4.0\r\nUID:");
        Raw(self.uid).write(out);
        out.push_str("\r\nFN:");
        Text(self.full_name()).write(out);
        out.push_str(CRLF);
        if let Some(name) = person.names.first() {
            out.push_str("N:");
            let parts = [
                &name.family_name,
                &name.given_name,
                &name.middle_name,
                &name.honorific_prefix,
                &name.honorific_suffix,
            ];
            Card::components(parts.iter().map(|p| p.as_deref()), out);
            out.push_str(CRLF);
        }
        Card::texts(
            "NICKNAME",
            person.nicknames.iter().map(|n| n.value.as_deref()),
            out,
        );
        Card::typed("EMAIL", &person.email_addresses, place, Value::Text, out);
        Card::typed("TEL", &person.phone_numbers, phone, Value::Text, out);
        Card::typed("URL", &person.urls, place, Value::Uri, out);
        for address in &person.addresses {
            out.push_str("ADR");
            if let Some(kind) = address.kind.as_deref().and_then(place) {
                let _ = write!(out, ";TYPE={kind}");
            }
            out.push(':');
            let parts = [
                &address.po_box,
                &address.extended_address,
                &address.street_address,
                &address.city,
                &address.region,
                &address.postal_code,
                &address.country,
            ];
            Card::components(parts.iter().map(|p| p.as_deref()), out);
            out.push_str(CRLF);
        }
        for organization in &person.organizations {
            if organization.name.is_some() || organization.department.is_some() {
                out.push_str("ORG:");
                let parts = [&organization.name, &organization.department];
                Card::components(parts.iter().map(|p| p.as_deref()), out);
                out.push_str(CRLF);
            }
            Card::texts("TITLE", [organization.title.as_deref()], out);
        }
        if let Some(birthday) = person.birthdays.iter().find_map(|b| b.date) {
            birthday.line("BDAY", out);
        } else {
            Card::texts(
                "BDAY;VALUE=text",
                person.birthdays.iter().map(|b| b.text.as_deref()),
                out,
            );
        }
        for event in &person.events {
            if event.kind.as_deref() == Some("anniversary")
                && let Some(date) = event.date
            {
                date.line("ANNIVERSARY", out);
            }
        }
        for im in &person.im_clients {
            let Some(user) = im.username.as_deref().filter(|u| !u.is_empty()) else {
                continue;
            };
            out.push_str("IMPP:");
            if !user.contains(':') {
                out.push_str(
                    im.protocol
                        .as_deref()
                        .and_then(|p| {
                            hashify::map!(p.as_bytes(), &'static str,
                                "skype" => "skype:",
                                "jabber" => "xmpp:",
                                "googleTalk" => "xmpp:",
                                "aim" => "aim:",
                                "yahoo" => "ymsgr:",
                                "msn" => "msnim:",
                                "icq" => "icq:",
                                "qq" => "mqq:",
                            )
                        })
                        .copied()
                        .unwrap_or("x-im:"),
                );
            }
            Raw(user).write(out);
            out.push_str(CRLF);
        }
        for sip in &person.sip_addresses {
            let Some(value) = sip.value.as_deref().filter(|v| !v.is_empty()) else {
                continue;
            };
            out.push_str("IMPP:");
            if !value.starts_with("sip:") {
                out.push_str("sip:");
            }
            Raw(value).write(out);
            out.push_str(CRLF);
        }
        for relation in &person.relations {
            let Some(name) = relation.person.as_deref().filter(|n| !n.is_empty()) else {
                continue;
            };
            out.push_str("RELATED;VALUE=text");
            if let Some(kind) = relation.kind.as_deref() {
                out.push_str(";TYPE=");
                Param(kind).write(out);
            }
            out.push(':');
            Text(name).write(out);
            out.push_str(CRLF);
        }
        Card::texts(
            "NOTE",
            person.biographies.iter().map(|b| b.value.as_deref()),
            out,
        );
        for field in &person.user_defined {
            if let (Some(key), Some(value)) = (field.key.as_deref(), field.value.as_deref()) {
                out.push_str("X-GOOGLE-FIELD;X-LABEL=");
                Param(key).write(out);
                out.push(':');
                Text(value).write(out);
                out.push_str(CRLF);
            }
        }
        let mut first = true;
        for label in person.memberships.iter().filter_map(|m| {
            let group = m
                .contact_group_membership
                .as_ref()?
                .contact_group_resource_name
                .as_deref()?;
            if group == STARRED_GROUP {
                Some(STARRED)
            } else {
                self.groups.get(group).map(|name| &**name)
            }
        }) {
            out.push_str(if first { "CATEGORIES:" } else { "," });
            first = false;
            Text(label).write(out);
        }
        if !first {
            out.push_str(CRLF);
        }
        out.push_str("END:VCARD\r\n");
    }

    fn full_name(&self) -> &str {
        let person = self.person;
        person
            .names
            .iter()
            .find_map(|n| n.display_name.as_deref())
            .or_else(|| person.organizations.iter().find_map(|o| o.name.as_deref()))
            .or_else(|| {
                person
                    .email_addresses
                    .iter()
                    .find_map(|e| e.value.as_deref())
            })
            .or_else(|| person.phone_numbers.iter().find_map(|p| p.value.as_deref()))
            .unwrap_or_default()
    }

    fn components<'a>(parts: impl Iterator<Item = Option<&'a str>>, out: &mut String) {
        for (at, part) in parts.enumerate() {
            if at > 0 {
                out.push(';');
            }
            if let Some(part) = part {
                Text(part).write(out);
            }
        }
    }

    fn texts<'a>(name: &str, values: impl IntoIterator<Item = Option<&'a str>>, out: &mut String) {
        for value in values.into_iter().flatten().filter(|v| !v.is_empty()) {
            out.push_str(name);
            out.push(':');
            Text(value).write(out);
            out.push_str(CRLF);
        }
    }

    fn typed(
        name: &str,
        values: &[Typed],
        kinds: fn(&str) -> Option<&'static str>,
        encoding: Value,
        out: &mut String,
    ) {
        for typed in values {
            let Some(value) = typed.value.as_deref().filter(|v| !v.is_empty()) else {
                continue;
            };
            out.push_str(name);
            if let Some(kind) = typed.kind.as_deref().and_then(kinds) {
                let _ = write!(out, ";TYPE={kind}");
            }
            out.push(':');
            match encoding {
                Value::Text => Text(value).write(out),
                Value::Uri => Raw(value).write(out),
            }
            out.push_str(CRLF);
        }
    }
}

impl Date {
    fn line(self, name: &str, out: &mut String) {
        if !(1..=12).contains(&self.month) || !(1..=31).contains(&self.day) {
            return;
        }
        if self.year == 0 {
            let _ = write!(out, "{name}:--{:02}{:02}\r\n", self.month, self.day);
        } else {
            let _ = write!(
                out,
                "{name}:{:04}{:02}{:02}\r\n",
                self.year, self.month, self.day
            );
        }
    }
}

fn place(kind: &str) -> Option<&'static str> {
    hashify::map!(kind.as_bytes(), &'static str,
        "home" => "home",
        "work" => "work",
    )
    .copied()
}

fn phone(kind: &str) -> Option<&'static str> {
    hashify::map!(kind.as_bytes(), &'static str,
        "home" => "home,voice",
        "work" => "work,voice",
        "mobile" => "cell",
        "homeFax" => "home,fax",
        "workFax" => "work,fax",
        "otherFax" => "fax",
        "pager" => "pager",
        "workMobile" => "work,cell",
        "workPager" => "work,pager",
        "main" => "voice",
    )
    .copied()
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/google/vcard/tests.rs"]
mod tests;
