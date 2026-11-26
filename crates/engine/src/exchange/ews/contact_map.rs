/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde_json::{Map, Value, json};

use crate::exchange::date::WireDate;
use crate::exchange::ews::parse::{ContactItemRaw, RawContactAddress};
use crate::exchange::vocab::ImAddress;

const SYNTHETIC_UID_PREFIX: &str = "vandelay-ews-syn-";

const PREFERRED: u32 = 1;

type Context = &'static str;

impl RawContactAddress {
    fn to_jscontact(&self, pref: Option<u32>) -> Value {
        let mut o = Map::new();
        o.insert("@type".to_owned(), Value::String("Address".to_owned()));
        let mut components: Vec<Value> = Vec::new();
        if let Some(s) = self.street.as_ref() {
            components.push(json!({"@type": "AddressComponent", "kind": "name", "value": s}));
        }
        if let Some(s) = self.city.as_ref() {
            components.push(json!({"@type": "AddressComponent", "kind": "locality", "value": s}));
        }
        if let Some(s) = self.state.as_ref() {
            components.push(json!({"@type": "AddressComponent", "kind": "region", "value": s}));
        }
        if let Some(s) = self.postal_code.as_ref() {
            components.push(json!({"@type": "AddressComponent", "kind": "postcode", "value": s}));
        }
        if let Some(s) = self.country.as_ref() {
            components.push(json!({"@type": "AddressComponent", "kind": "country", "value": s}));
        }
        if !components.is_empty() {
            o.insert("components".to_owned(), Value::Array(components));
        }
        let mut contexts = Map::new();
        if let Some(context) = hashify::map_ignore_case!(
            self.key.as_bytes(),
            Context,
            "business" => "work",
            "work" => "work",
            "home" => "private",
        ) {
            contexts.insert((*context).to_owned(), Value::Bool(true));
        }
        if !contexts.is_empty() {
            o.insert("contexts".to_owned(), Value::Object(contexts));
        }
        if let Some(pref) = pref {
            o.insert("pref".to_owned(), Value::from(pref));
        }
        Value::Object(o)
    }
}

impl ContactItemRaw {
    pub fn synthetic_uid(item_id: &str) -> String {
        let hash = blake3::hash(item_id.as_bytes()).to_hex();
        format!("{SYNTHETIC_UID_PREFIX}{hash}")
    }

    pub fn to_jscontact(&self) -> Value {
        let raw = self;
        let mut card = Map::new();
        card.insert("@type".to_owned(), Value::String("Card".to_owned()));
        card.insert("version".to_owned(), Value::String("1.0".to_owned()));
        if raw.is_group {
            card.insert("kind".to_owned(), Value::String("group".to_owned()));
            let mut members = Map::new();
            for m in &raw.members {
                let key = match m.email.as_ref() {
                    Some(email) => format!("mailto:{email}"),
                    None => match m.name.as_ref() {
                        Some(name) => name.clone(),
                        None => continue,
                    },
                };
                members.insert(key, Value::Bool(true));
            }
            if !members.is_empty() {
                card.insert("members".to_owned(), Value::Object(members));
            }
        }
        if let Some(full) = raw.display_name.as_ref() {
            let mut name = Map::new();
            name.insert("@type".to_owned(), Value::String("Name".to_owned()));
            name.insert("full".to_owned(), Value::String(full.clone()));
            let components = raw.name_components();
            if !components.is_empty() {
                name.insert("components".to_owned(), Value::Array(components));
            }
            card.insert("name".to_owned(), Value::Object(name));
        }
        if let Some(n) = raw.nickname.as_ref() {
            card.insert(
                "nicknames".to_owned(),
                json!({"1": {"@type": "Nickname", "name": n}}),
            );
        }
        let mut organizations: Map<String, Value> = Map::new();
        let mut have_org = false;
        let mut org_inner: Map<String, Value> = Map::new();
        org_inner.insert("@type".to_owned(), Value::String("Organization".to_owned()));
        if let Some(co) = raw.company_name.as_ref() {
            org_inner.insert("name".to_owned(), Value::String(co.clone()));
            have_org = true;
        }
        let mut org_units: Vec<Value> = Vec::new();
        if let Some(dep) = raw.department.as_ref() {
            org_units.push(json!({"@type": "OrgUnit", "name": dep}));
        }
        if let Some(office) = raw.office_location.as_ref() {
            org_units.push(json!({"@type": "OrgUnit", "name": office}));
        }
        if !org_units.is_empty() {
            org_inner.insert("units".to_owned(), Value::Array(org_units));
            have_org = true;
        }
        if have_org {
            organizations.insert("1".to_owned(), Value::Object(org_inner));
        }
        let mut next_org_idx = 2u32;
        for extra in &raw.companies {
            if matches!(raw.company_name.as_deref(), Some(c) if c == extra) {
                continue;
            }
            organizations.insert(
                next_org_idx.to_string(),
                json!({"@type": "Organization", "name": extra}),
            );
            next_org_idx += 1;
        }
        if !organizations.is_empty() {
            card.insert("organizations".to_owned(), Value::Object(organizations));
        }
        if let Some(t) = raw.job_title.as_ref() {
            card.insert(
                "titles".to_owned(),
                json!({"1": {"@type": "Title", "name": t}}),
            );
        }
        {
            let mut map = Map::new();
            for (i, (key, addr)) in raw
                .emails
                .iter()
                .filter(|(_, v)| !v.trim().is_empty())
                .enumerate()
            {
                let mut entry = Map::new();
                entry.insert("@type".to_owned(), Value::String("EmailAddress".to_owned()));
                entry.insert("address".to_owned(), Value::String(addr.clone()));
                entry.insert("contexts".to_owned(), ContactItemRaw::email_contexts(key));
                map.insert((i + 1).to_string(), Value::Object(entry));
            }
            if !map.is_empty() {
                card.insert("emails".to_owned(), Value::Object(map));
            }
        }
        {
            let mut map = Map::new();
            for (i, (key, num)) in raw
                .phones
                .iter()
                .filter(|(_, v)| !v.trim().is_empty())
                .enumerate()
            {
                let mut entry = Map::new();
                entry.insert("@type".to_owned(), Value::String("Phone".to_owned()));
                entry.insert("number".to_owned(), Value::String(num.clone()));
                entry.insert("contexts".to_owned(), ContactItemRaw::phone_contexts(key));
                entry.insert("features".to_owned(), ContactItemRaw::phone_features(key));
                map.insert((i + 1).to_string(), Value::Object(entry));
            }
            if !map.is_empty() {
                card.insert("phones".to_owned(), Value::Object(map));
            }
        }
        {
            let mut map = Map::new();
            for (i, (key, addr)) in raw
                .ims
                .iter()
                .filter_map(|(key, value)| Some((key, ImAddress::parse(value)?)))
                .enumerate()
            {
                let entry_id = (i + 1).to_string();
                let mut entry = addr.online_service();
                if let Some(service) = ContactItemRaw::im_service_from_key(key) {
                    entry.insert("service".to_owned(), Value::String(service));
                }
                map.insert(entry_id, Value::Object(entry));
            }
            if !map.is_empty() {
                card.insert("onlineServices".to_owned(), Value::Object(map));
            }
        }
        if !raw.addresses.is_empty() {
            let pref_key = raw
                .postal_address_index
                .as_deref()
                .filter(|p| !p.is_empty());
            let mut map = Map::new();
            for (i, addr) in raw.addresses.iter().enumerate() {
                let entry_id = (i + 1).to_string();
                let pref = pref_key
                    .is_some_and(|p| p.eq_ignore_ascii_case(&addr.key))
                    .then_some(PREFERRED);
                map.insert(entry_id, addr.to_jscontact(pref));
            }
            card.insert("addresses".to_owned(), Value::Object(map));
        }
        if let Some(url) = raw.url.as_ref() {
            card.insert(
                "links".to_owned(),
                json!({"1": {"@type": "Link", "uri": url}}),
            );
        }
        if let Some(bday) = raw.birthday.as_ref()
            && let Some(partial) = WireDate(bday).partial_date()
        {
            card.insert(
                "anniversaries".to_owned(),
                json!({"birth": {"@type": "Anniversary", "kind": "birth", "date": partial}}),
            );
        }
        if let Some(anniv) = raw.wedding_anniversary.as_ref()
            && let Some(partial) = WireDate(anniv).partial_date()
        {
            let key = "wedding";
            let entry = json!({"@type": "Anniversary", "kind": "wedding", "date": partial});
            if let Some(map) = card.get_mut("anniversaries").and_then(Value::as_object_mut) {
                map.insert(key.to_owned(), entry);
            } else {
                card.insert("anniversaries".to_owned(), json!({ key: entry }));
            }
        }
        if !raw.categories.is_empty() {
            let mut keywords = Map::new();
            for cat in &raw.categories {
                keywords.insert(cat.to_ascii_lowercase(), Value::Bool(true));
            }
            card.insert("keywords".to_owned(), Value::Object(keywords));
        }
        if let Some(notes) = raw.notes.as_ref().filter(|n| !n.trim().is_empty()) {
            card.insert(
                "notes".to_owned(),
                json!({"1": {"@type": "Note", "note": notes}}),
            );
        }
        Value::Object(card)
    }

    fn name_components(&self) -> Vec<Value> {
        let raw = self;
        let mut out: Vec<Value> = Vec::new();
        if let Some(v) = raw.given_name.as_ref() {
            out.push(json!({"@type": "NameComponent", "kind": "given", "value": v}));
        }
        if let Some(v) = raw.middle_name.as_ref() {
            out.push(json!({"@type": "NameComponent", "kind": "given2", "value": v}));
        }
        if let Some(v) = raw.surname.as_ref() {
            out.push(json!({"@type": "NameComponent", "kind": "surname", "value": v}));
        }
        if let Some(v) = raw.generation.as_ref() {
            out.push(json!({"@type": "NameComponent", "kind": "generation", "value": v}));
        }
        out
    }

    fn email_contexts(key: &str) -> Value {
        let mut o = Map::new();
        let lower = key.to_ascii_lowercase();
        if lower.contains("business") || lower.contains("work") {
            o.insert("work".to_owned(), Value::Bool(true));
        } else if lower.contains("home") {
            o.insert("private".to_owned(), Value::Bool(true));
        }
        Value::Object(o)
    }

    fn phone_contexts(key: &str) -> Value {
        let mut o = Map::new();
        let lower = key.to_ascii_lowercase();
        if lower.starts_with("business") || lower.starts_with("company") {
            o.insert("work".to_owned(), Value::Bool(true));
        } else if lower.starts_with("home") || lower.starts_with("mobile") {
            o.insert("private".to_owned(), Value::Bool(true));
        }
        Value::Object(o)
    }

    fn phone_features(key: &str) -> Value {
        let mut o = Map::new();
        let lower = key.to_ascii_lowercase();
        if lower.contains("mobile") {
            o.insert("mobile".to_owned(), Value::Bool(true));
        } else if lower.contains("fax") {
            o.insert("fax".to_owned(), Value::Bool(true));
        } else if lower.contains("pager") {
            o.insert("pager".to_owned(), Value::Bool(true));
        } else {
            o.insert("voice".to_owned(), Value::Bool(true));
        }
        Value::Object(o)
    }

    fn im_service_from_key(key: &str) -> Option<String> {
        let trimmed: String = key.chars().filter(|c| !c.is_ascii_digit()).collect();
        let canonical = trimmed.trim_start_matches("ImAddress");
        if canonical.is_empty() {
            return None;
        }
        Some(canonical.to_owned())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/ews/contact_map/tests.rs"]
mod tests;
