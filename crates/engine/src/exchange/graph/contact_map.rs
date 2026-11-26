/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde_json::{Map, Value, json};

use crate::exchange::date::WireDate;
use crate::exchange::graph::error::GraphError;
use crate::exchange::vocab::ImAddress;

#[derive(Debug, Clone)]
pub struct ConvertedContact {
    pub uid: String,
    pub data: Value,
}

const SYNTHETIC_UID_PREFIX: &str = "vandelay-graph-";

#[derive(Debug, Clone, Copy)]
pub struct GraphContact<'a>(pub &'a Value);

impl GraphContact<'_> {
    pub fn convert(self) -> Result<ConvertedContact, GraphError> {
        let graph_contact = self.0;
        let graph_id = graph_contact
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| GraphError::Malformed("contact has no id".to_owned()))?;
        let uid = GraphContact::synthetic_uid(graph_id);

        let mut card = Map::new();
        card.insert("@type".to_owned(), Value::from("Card"));
        card.insert("version".to_owned(), Value::from("1.0"));
        card.insert("uid".to_owned(), Value::from(uid.clone()));
        card.insert("kind".to_owned(), Value::from("individual"));

        let mut name_object = Map::new();
        name_object.insert("@type".to_owned(), Value::from("Name"));
        if let Some(display) = graph_contact.get("displayName").and_then(Value::as_str)
            && !display.is_empty()
        {
            name_object.insert("full".to_owned(), Value::from(display.to_owned()));
        }
        let name_slots = [
            ("title", graph_contact.get("title").and_then(Value::as_str)),
            (
                "given",
                graph_contact.get("givenName").and_then(Value::as_str),
            ),
            (
                "given2",
                graph_contact.get("middleName").and_then(Value::as_str),
            ),
            (
                "surname",
                graph_contact.get("surname").and_then(Value::as_str),
            ),
            (
                "generation",
                graph_contact.get("generation").and_then(Value::as_str),
            ),
        ];
        let mut components: Vec<Value> = Vec::new();
        let mut indices = [None; 5];
        for ((kind, value), index) in name_slots.into_iter().zip(indices.iter_mut()) {
            let Some(v) = value else { continue };
            if v.is_empty() {
                continue;
            }
            *index = Some(components.len());
            components.push(json!({"@type": "NameComponent", "kind": kind, "value": v}));
        }
        let [_, given_index, _, surname_index, _] = indices;
        if !components.is_empty() {
            name_object.insert("components".to_owned(), Value::Array(components));
        }
        if name_object.contains_key("full") || name_object.contains_key("components") {
            card.insert("name".to_owned(), Value::Object(name_object));
        }

        if let Some(nick) = graph_contact.get("nickName").and_then(Value::as_str)
            && !nick.is_empty()
        {
            let mut nicks = Map::new();
            nicks.insert(
                "nick-1".to_owned(),
                json!({"@type": "Nickname", "name": nick}),
            );
            card.insert("nicknames".to_owned(), Value::Object(nicks));
        }

        let mut emails = Map::new();
        if let Some(addrs) = graph_contact
            .get("emailAddresses")
            .and_then(Value::as_array)
        {
            for (i, e) in addrs.iter().enumerate() {
                let Some(addr) = e.get("address").and_then(Value::as_str) else {
                    continue;
                };
                if addr.is_empty() {
                    continue;
                }
                let key = format!("email-{}", i + 1);
                let mut entry = Map::new();
                entry.insert("@type".to_owned(), Value::from("EmailAddress"));
                entry.insert("address".to_owned(), Value::from(addr.to_owned()));
                if i == 0 {
                    entry.insert("pref".to_owned(), Value::from(1));
                }
                emails.insert(key, Value::Object(entry));
            }
        }
        if !emails.is_empty() {
            card.insert("emails".to_owned(), Value::Object(emails));
        }

        let mut phones = Map::new();
        GraphContact::push_phones(
            &mut phones,
            graph_contact
                .get("businessPhones")
                .and_then(Value::as_array),
            "work",
        );
        GraphContact::push_phones(
            &mut phones,
            graph_contact.get("homePhones").and_then(Value::as_array),
            "private",
        );
        if let Some(mobile) = graph_contact.get("mobilePhone").and_then(Value::as_str)
            && !mobile.is_empty()
        {
            let key = format!("phone-{}", phones.len() + 1);
            phones.insert(
                key,
                json!({
                    "@type": "Phone",
                    "number": mobile,
                    "features": {"mobile": true, "voice": true}
                }),
            );
        }
        if !phones.is_empty() {
            card.insert("phones".to_owned(), Value::Object(phones));
        }

        let mut addresses = Map::new();
        GraphContact::push_address(
            &mut addresses,
            graph_contact.get("homeAddress"),
            Some("private"),
        );
        GraphContact::push_address(
            &mut addresses,
            graph_contact.get("businessAddress"),
            Some("work"),
        );
        GraphContact::push_address(&mut addresses, graph_contact.get("otherAddress"), None);
        if !addresses.is_empty() {
            card.insert("addresses".to_owned(), Value::Object(addresses));
        }

        let mut organizations = Map::new();
        let has_company = graph_contact
            .get("companyName")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_dept = graph_contact
            .get("department")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_office = graph_contact
            .get("officeLocation")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_title = graph_contact
            .get("jobTitle")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if has_company || has_dept || has_office {
            let mut org = Map::new();
            org.insert("@type".to_owned(), Value::from("Organization"));
            if let Some(name) = graph_contact.get("companyName").and_then(Value::as_str)
                && !name.is_empty()
            {
                org.insert("name".to_owned(), Value::from(name.to_owned()));
            }
            let mut units: Vec<Value> = Vec::new();
            if let Some(dept) = graph_contact.get("department").and_then(Value::as_str)
                && !dept.is_empty()
            {
                units.push(json!({"@type": "OrgUnit", "name": dept}));
            }
            if let Some(office) = graph_contact.get("officeLocation").and_then(Value::as_str)
                && !office.is_empty()
            {
                units.push(json!({"@type": "OrgUnit", "name": office}));
            }
            if !units.is_empty() {
                org.insert("units".to_owned(), Value::Array(units));
            }
            organizations.insert("org-1".to_owned(), Value::Object(org));
        }
        if has_title
            && let Some(title) = graph_contact.get("jobTitle").and_then(Value::as_str)
            && !title.is_empty()
        {
            let mut titles = Map::new();
            let mut title_obj = Map::new();
            title_obj.insert("@type".to_owned(), Value::from("Title"));
            title_obj.insert("name".to_owned(), Value::from(title.to_owned()));
            if organizations.contains_key("org-1") {
                title_obj.insert("organizationId".to_owned(), Value::from("org-1"));
            }
            titles.insert("title-1".to_owned(), Value::Object(title_obj));
            card.insert("titles".to_owned(), Value::Object(titles));
        }
        let has_org_one = organizations.contains_key("org-1");
        if !organizations.is_empty() {
            card.insert("organizations".to_owned(), Value::Object(organizations));
        }

        if let Some(notes) = graph_contact.get("personalNotes").and_then(Value::as_str)
            && !notes.is_empty()
        {
            let mut map = Map::new();
            map.insert("note-1".to_owned(), json!({"@type": "Note", "note": notes}));
            card.insert("notes".to_owned(), Value::Object(map));
        }

        let mut localizations = Map::new();
        let mut ja = Map::new();
        if let Some(name) = graph_contact.get("yomiCompanyName").and_then(Value::as_str)
            && !name.is_empty()
            && has_org_one
        {
            ja.insert(
                "organizations/org-1/name".to_owned(),
                Value::from(name.to_owned()),
            );
        }
        if let Some(name) = graph_contact.get("yomiGivenName").and_then(Value::as_str)
            && !name.is_empty()
            && let Some(idx) = given_index
        {
            ja.insert(
                format!("name/components/{idx}/value"),
                Value::from(name.to_owned()),
            );
        }
        if let Some(name) = graph_contact.get("yomiSurname").and_then(Value::as_str)
            && !name.is_empty()
            && let Some(idx) = surname_index
        {
            ja.insert(
                format!("name/components/{idx}/value"),
                Value::from(name.to_owned()),
            );
        }
        if !ja.is_empty() {
            localizations.insert("ja".to_owned(), Value::Object(ja));
        }
        if !localizations.is_empty() {
            card.insert("localizations".to_owned(), Value::Object(localizations));
        }

        if let Some(birthday) = graph_contact.get("birthday").and_then(Value::as_str)
            && let Some(date) = WireDate(birthday).partial_date()
        {
            let mut anniversaries = Map::new();
            anniversaries.insert(
                "anniversary-1".to_owned(),
                json!({
                    "@type": "Anniversary",
                    "kind": "birth",
                    "date": date,
                }),
            );
            card.insert("anniversaries".to_owned(), Value::Object(anniversaries));
        }

        if let Some(link) = graph_contact
            .get("businessHomePage")
            .and_then(Value::as_str)
            && !link.is_empty()
        {
            let mut links = Map::new();
            links.insert(
                "link-1".to_owned(),
                json!({"@type": "Link", "uri": link, "contexts": {"work": true}}),
            );
            card.insert("links".to_owned(), Value::Object(links));
        }

        if let Some(cats) = graph_contact.get("categories").and_then(Value::as_array) {
            let mut keywords = Map::new();
            for cat in cats.iter().filter_map(Value::as_str) {
                if !cat.trim().is_empty() {
                    keywords.insert(cat.to_ascii_lowercase(), Value::Bool(true));
                }
            }
            if !keywords.is_empty() {
                card.insert("keywords".to_owned(), Value::Object(keywords));
            }
        }

        if let Some(ims) = graph_contact.get("imAddresses").and_then(Value::as_array) {
            let mut services = Map::new();
            for (i, addr) in ims
                .iter()
                .filter_map(Value::as_str)
                .filter_map(ImAddress::parse)
                .enumerate()
            {
                services.insert((i + 1).to_string(), Value::Object(addr.online_service()));
            }
            if !services.is_empty() {
                card.insert("onlineServices".to_owned(), Value::Object(services));
            }
        }

        if let Some(created) = graph_contact.get("createdDateTime").and_then(Value::as_str) {
            card.insert(
                "created".to_owned(),
                Value::from(WireDate(created).without_fraction()),
            );
        }
        if let Some(updated) = graph_contact
            .get("lastModifiedDateTime")
            .and_then(Value::as_str)
        {
            card.insert(
                "updated".to_owned(),
                Value::from(WireDate(updated).without_fraction()),
            );
        }

        Ok(ConvertedContact {
            uid,
            data: Value::Object(card),
        })
    }

    pub fn synthetic_uid(graph_id: &str) -> String {
        let hash = blake3::hash(graph_id.as_bytes());
        format!("{SYNTHETIC_UID_PREFIX}{}", hash.to_hex())
    }

    fn push_phones(target: &mut Map<String, Value>, list: Option<&Vec<Value>>, context: &str) {
        let Some(list) = list else { return };
        for n in list.iter().filter_map(Value::as_str) {
            if n.is_empty() {
                continue;
            }
            let key = format!("phone-{}", target.len() + 1);
            target.insert(
                key,
                json!({
                    "@type": "Phone",
                    "number": n,
                    "contexts": {context: true}
                }),
            );
        }
    }

    fn push_address(
        target: &mut Map<String, Value>,
        source: Option<&Value>,
        context: Option<&str>,
    ) {
        let Some(source) = source else { return };
        let Some(map) = source.as_object() else {
            return;
        };
        let street = map
            .get("street")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let component_fields: Vec<(&str, &str)> = [
            ("city", "locality"),
            ("state", "region"),
            ("postalCode", "postcode"),
            ("countryOrRegion", "country"),
        ]
        .into_iter()
        .filter_map(|(graph_key, jsc_kind)| {
            map.get(graph_key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| (jsc_kind, s))
        })
        .collect();
        if street.is_none() && component_fields.is_empty() {
            return;
        }
        let mut address = Map::new();
        address.insert("@type".to_owned(), Value::from("Address"));
        if let Some(context) = context {
            address.insert("contexts".to_owned(), json!({context: true}));
        }
        if let Some(s) = street {
            address.insert("full".to_owned(), Value::from(s.to_owned()));
        }
        if !component_fields.is_empty() {
            let components: Vec<Value> = component_fields
                .iter()
                .map(|(kind, value)| json!({"@type": "AddressComponent", "kind": kind, "value": value}))
                .collect();
            address.insert("components".to_owned(), Value::Array(components));
        }
        let key = format!("addr-{}", target.len() + 1);
        target.insert(key, Value::Object(address));
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/graph/contact_map/tests.rs"]
mod tests;
