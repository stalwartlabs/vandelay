/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;

use encodify::base64::STANDARD;
use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use zeroize::Zeroizing;

pub const DOMAINS: &str = "get/domain/all";
pub const ALIAS_DOMAINS: &str = "get/alias-domain/all";
pub const MAILBOXES: &str = "get/mailbox/all";
pub const MAILBOX: &str = "get/mailbox";
pub const ALIASES: &str = "get/alias/all";
pub const ALIAS: &str = "get/alias";
pub const RESOURCES: &str = "get/resource/all";
pub const GROUPS: &str = "get/mailbox-group/all";
pub const BCC_MAPS: &str = "get/bcc/all";
pub const RECIPIENT_MAPS: &str = "get/recipient_map/all";
pub const DKIM: &str = "get/dkim";

const MAX_ROWS: usize = 1 << 20;
const INACTIVE: i64 = 0;
const LOGIN_DISALLOWED: i64 = 2;
const EMPTY_JSON_STRING: &str = "\"\"";
const DECODED_TWICE: [char; 3] = ['%', '+', '&'];

pub(super) fn path_value(value: &str) -> Option<Cow<'_, str>> {
    if value.contains('/') {
        return None;
    }
    if !value.contains(DECODED_TWICE) {
        return Some(Cow::Borrowed(value));
    }
    let mut encoded = String::with_capacity(value.len() * 3);
    for symbol in value.chars() {
        match symbol {
            '%' => encoded.push_str("%25"),
            '+' => encoded.push_str("%2B"),
            '&' => encoded.push_str("%26"),
            _ => encoded.push(symbol),
        }
    }
    Some(Cow::Owned(encoded))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rows<T>(pub Vec<T>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneRow<T>(pub Option<T>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Int(pub i64);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DomainRow {
    pub domain_name: Box<str>,
    #[serde(default)]
    pub active: Int,
    #[serde(default)]
    pub backupmx: Int,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AliasDomainRow {
    pub alias_domain: Box<str>,
    pub target_domain: Box<str>,
    #[serde(default)]
    pub active: Int,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MailboxRow {
    pub username: Box<str>,
    #[serde(default)]
    pub name: Option<Box<str>>,
    #[serde(default)]
    pub active: Int,
    #[serde(default)]
    pub quota: Int,
    #[serde(default)]
    pub quota_used: Int,
    #[serde(default)]
    pub messages: Int,
    #[serde(default)]
    pub authsource: Option<Box<str>>,
    #[serde(default)]
    pub attributes: Attributes,
    #[serde(default)]
    pub sender_acl: Vec<Box<str>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Attributes {
    #[serde(default)]
    pub shared: Int,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AliasRow {
    pub id: Int,
    pub address: Box<str>,
    pub goto: Box<str>,
    #[serde(default)]
    pub active: Int,
    #[serde(default)]
    pub group_id: Option<Int>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ResourceRow {
    pub name: Box<str>,
    #[serde(default)]
    pub description: Option<Box<str>>,
    pub kind: Box<str>,
    #[serde(default)]
    pub multiple_bookings: Int,
    #[serde(default)]
    pub active: Int,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GroupRow {
    pub id: Int,
    pub name: Box<str>,
    #[serde(default)]
    pub address: Option<Box<str>>,
    #[serde(default)]
    pub members: Vec<GroupMember>,
    #[serde(default)]
    pub active: Int,
    #[serde(default)]
    pub send_as: Vec<Box<str>>,
    #[serde(default)]
    pub imap_grants: Vec<ImapGrant>,
    #[serde(default)]
    pub sogo_grants: Vec<SogoGrant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ImapGrant {
    pub owner: Box<str>,
    #[serde(default)]
    pub rights: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SogoGrant {
    pub owner: Box<str>,
    #[serde(default, rename = "type")]
    pub folder_type: Box<str>,
    #[serde(default)]
    pub folder: Box<str>,
    #[serde(default)]
    pub access: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GroupMember {
    pub username: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BccRow {
    pub id: Int,
    pub local_dest: Box<str>,
    pub bcc_dest: Box<str>,
    #[serde(default)]
    pub active: Int,
    #[serde(rename = "type")]
    pub direction: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RecipientMapRow {
    pub id: Int,
    pub recipient_map_old: Box<str>,
    pub recipient_map_new: Box<str>,
    #[serde(default)]
    pub active: Int,
}

#[derive(Debug, Default, Deserialize)]
pub struct LoginState {
    #[serde(default)]
    pub username: Option<Box<str>>,
    #[serde(default)]
    pub active: Option<Int>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DkimRow<'a> {
    #[serde(default)]
    pub dkim_selector: Selector,
    #[serde(default, borrow)]
    pub privkey: Option<HiddenKey<'a>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Selector(pub Option<Box<str>>);

#[derive(Deserialize)]
#[serde(transparent)]
pub struct HiddenKey<'a>(#[serde(borrow)] &'a RawValue);

impl HiddenKey<'_> {
    pub fn is_empty(&self) -> bool {
        self.0.get() == EMPTY_JSON_STRING
    }

    pub fn decode(&self) -> Option<Zeroizing<Vec<u8>>> {
        let text = self.0.get().strip_prefix('"')?.strip_suffix('"')?;
        let mut unescaped = Zeroizing::new(Vec::with_capacity(text.len()));
        let mut parts = text.split('\\');
        unescaped.extend_from_slice(parts.next()?.as_bytes());
        for part in parts {
            unescaped.extend_from_slice(part.strip_prefix('/')?.as_bytes());
        }
        let decoded = STANDARD.decode_in_place(&mut unescaped).ok()?.len();
        unescaped.truncate(decoded);
        Some(unescaped)
    }
}

impl fmt::Debug for HiddenKey<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HiddenKey(redacted)")
    }
}

impl<'de> Deserialize<'de> for Selector {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Selector, D::Error> {
        deserializer.deserialize_any(SelectorVisitor)
    }
}

struct SelectorVisitor;

impl Visitor<'_> for SelectorVisitor {
    type Value = Selector;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a DKIM selector or false")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Selector, E> {
        Ok(Selector((!value.is_empty()).then(|| value.into())))
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Selector, E> {
        match value {
            false => Ok(Selector(None)),
            true => Err(E::invalid_value(de::Unexpected::Bool(true), &self)),
        }
    }

    fn visit_unit<E: de::Error>(self) -> Result<Selector, E> {
        Ok(Selector(None))
    }
}

impl Int {
    pub const fn refuses_login(self) -> bool {
        self.0 == INACTIVE
    }

    pub const fn disallows_login(self) -> bool {
        self.0 == LOGIN_DISALLOWED
    }

    pub const fn is_set(self) -> bool {
        self.0 != 0
    }

    pub fn bytes(self) -> Option<u64> {
        u64::try_from(self.0).ok().filter(|bytes| *bytes > 0)
    }
}

impl<'de> Deserialize<'de> for Int {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Int, D::Error> {
        deserializer.deserialize_any(IntVisitor)
    }
}

struct IntVisitor;

impl Visitor<'_> for IntVisitor {
    type Value = Int;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an integer, or an integer as a string")
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Int, E> {
        Ok(Int(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Int, E> {
        i64::try_from(value)
            .map(Int)
            .map_err(|_| E::invalid_value(de::Unexpected::Unsigned(value), &self))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Int, E> {
        if value.fract() == 0.0 && value.abs() < 9.0e15 {
            Ok(Int(value as i64))
        } else {
            Err(E::invalid_value(de::Unexpected::Float(value), &self))
        }
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Int, E> {
        Ok(Int(i64::from(value)))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Int, E> {
        value
            .trim()
            .parse()
            .map(Int)
            .map_err(|_| E::invalid_value(de::Unexpected::Str(value), &self))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Int, E> {
        Ok(Int(0))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Rows<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Rows<T>, D::Error> {
        deserializer.deserialize_any(RowsVisitor(PhantomData))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OneRow<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<OneRow<T>, D::Error> {
        match MaybeRow::<T>::deserialize(deserializer)? {
            MaybeRow::Empty(Empty {}) => Ok(OneRow(None)),
            MaybeRow::Row(row) => Ok(OneRow(Some(row))),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeRow<T> {
    Empty(Empty),
    Row(T),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

struct RowsVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for RowsVisitor<T> {
    type Value = Rows<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of rows, or {} for none")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Rows<T>, A::Error> {
        let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_ROWS));
        while let Some(row) = seq.next_element()? {
            if rows.len() == MAX_ROWS {
                return Err(de::Error::invalid_length(MAX_ROWS + 1, &self));
            }
            rows.push(row);
        }
        Ok(Rows(rows))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Rows<T>, A::Error> {
        match map.next_key::<IgnoredAny>()? {
            None => Ok(Rows(Vec::new())),
            Some(_) => Err(de::Error::invalid_type(de::Unexpected::Map, &self)),
        }
    }
}
