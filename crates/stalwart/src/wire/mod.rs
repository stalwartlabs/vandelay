/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod account;
pub mod action;
pub mod allowed_ip;
pub mod dkim;
pub mod domain;
pub mod mailing_list;
pub mod role;
pub mod sieve;

use std::fmt::{self, Write};
use std::marker::PhantomData;

use serde::de::{DeserializeOwned, Error as DeError, MapAccess, Visitor};
use serde::ser::{Error as _, SerializeMap};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub use vandelay_engine::jmap::wire::JmapId;
use vandelay_engine::logging::BodyTrace;

const MAX_LIST_INDEX: usize = 4096;

pub trait XObject: DeserializeOwned + Serialize {
    const NAME: &'static str;
    const SET_TRACE: BodyTrace = BodyTrace::Show;
    type Filter<'a>: Serialize;
}

pub trait SetKey {
    fn key(&self) -> &str;
}

impl SetKey for Box<str> {
    fn key(&self) -> &str {
        self
    }
}

impl SetKey for JmapId {
    fn key(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Set<T>(pub Vec<T>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List<T>(pub Vec<T>);

impl<T> Default for Set<T> {
    fn default() -> Self {
        Set(Vec::new())
    }
}

impl<T> Default for List<T> {
    fn default() -> Self {
        List(Vec::new())
    }
}

impl<T> Set<T> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<T> List<T> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Set<Box<str>> {
    pub fn holds(&self, name: &str) -> bool {
        self.0.iter().any(|member| &**member == name)
    }

    pub fn add(&mut self, name: &str) {
        if !self.holds(name) {
            self.0.push(name.into());
        }
    }

    pub fn remove(&mut self, name: &str) {
        self.0.retain(|member| &**member != name);
    }
}

impl<T: SetKey> Serialize for Set<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for member in &self.0 {
            map.serialize_entry(member.key(), &true)?;
        }
        map.end()
    }
}

impl<'de, T: From<String>> Deserialize<'de> for Set<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SetVisitor<T>(PhantomData<T>);
        impl<'de, T: From<String>> Visitor<'de> for SetVisitor<T> {
            type Value = Set<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a set encoded as an object of booleans")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Set<T>, A::Error> {
                let mut out = Vec::new();
                while let Some((key, present)) = access.next_entry::<String, bool>()? {
                    if present {
                        out.push(T::from(key));
                    }
                }
                Ok(Set(out))
            }
        }
        deserializer.deserialize_map(SetVisitor(PhantomData))
    }
}

impl<T: Serialize> Serialize for List<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        let mut key = String::with_capacity(4);
        for (index, item) in self.0.iter().enumerate() {
            key.clear();
            write!(key, "{index}").map_err(S::Error::custom)?;
            map.serialize_entry(key.as_str(), item)?;
        }
        map.end()
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for List<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ListVisitor<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for ListVisitor<T> {
            type Value = List<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list encoded as an object keyed by index")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<List<T>, A::Error> {
                let mut indexed: Vec<(usize, T)> = Vec::new();
                while let Some(key) = access.next_key::<String>()? {
                    let index = key
                        .parse::<usize>()
                        .ok()
                        .filter(|index| *index < MAX_LIST_INDEX)
                        .ok_or_else(|| DeError::custom("invalid list index"))?;
                    indexed.push((index, access.next_value()?));
                }
                indexed.sort_unstable_by_key(|(index, _)| *index);
                Ok(List(indexed.into_iter().map(|(_, item)| item).collect()))
            }
        }
        deserializer.deserialize_map(ListVisitor(PhantomData))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailAlias {
    pub name: Box<str>,
    pub domain_id: JmapId,
    #[serde(default = "enabled")]
    pub enable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Box<str>>,
}

const fn enabled() -> bool {
    true
}

pub(crate) fn deserialize_parsed<'de, D, T, E>(
    deserializer: D,
    parse: fn(&str) -> Result<T, E>,
) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    E: fmt::Display,
{
    struct ParsedVisitor<T, E>(fn(&str) -> Result<T, E>);
    impl<T, E: fmt::Display> Visitor<'_> for ParsedVisitor<T, E> {
        type Value = T;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a string")
        }
        fn visit_str<Err: DeError>(self, value: &str) -> Result<T, Err> {
            (self.0)(value).map_err(Err::custom)
        }
    }
    deserializer.deserialize_str(ParsedVisitor(parse))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/wire/tests.rs"]
mod tests;
