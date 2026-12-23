/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::str;

use serde::ser::{Serialize, Serializer};
use serde_json::Value;
use smallvec::SmallVec;

use crate::archive::LocalId;

const FIELD_SEPARATOR: &[u8] = b"\x1f";
const MESSAGE_ID_SEPARATOR: &str = "\x1f";
const KEY_LEN: usize = 32;
const MAX_SCANNED_GROUPS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Key32(pub [u8; KEY_LEN]);

impl Key32 {
    pub const ZERO: Key32 = Key32([0; KEY_LEN]);

    pub fn of_fields(fields: &[&str]) -> Key32 {
        let mut hasher = blake3::Hasher::new();
        let mut fields = fields.iter();
        if let Some(first) = fields.next() {
            hasher.update(first.as_bytes());
        }
        for field in fields {
            hasher.update(FIELD_SEPARATOR);
            hasher.update(field.as_bytes());
        }
        Key32(*hasher.finalize().as_bytes())
    }

    pub fn identity(name: &str, email: &str) -> Key32 {
        Key32::of_fields(&[name, &email.to_lowercase()])
    }

    pub fn participant_identity(calendar_address: &str, name: &str) -> Key32 {
        Key32::of_fields(&[&calendar_address.to_lowercase(), name])
    }

    pub fn from_hex(text: &str) -> Option<Key32> {
        let bytes = text.as_bytes();
        if bytes.len() != KEY_LEN * 2 {
            return None;
        }
        let mut out = [0u8; KEY_LEN];
        for (slot, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
            *slot = u8::from_str_radix(str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(Key32(out))
    }
}

impl fmt::Display for Key32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Serialize for Key32 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MessageId<'a>(pub &'a str);

impl MessageId<'_> {
    pub fn normalized(self) -> String {
        let t = self.0.trim();
        let t = t.strip_prefix('<').unwrap_or(t);
        let t = t.strip_suffix('>').unwrap_or(t);
        t.trim().to_lowercase()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FoldedName(String);

impl FoldedName {
    pub fn new(name: &str) -> FoldedName {
        FoldedName(name.trim().to_lowercase())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EmailKey {
    MessageId(String),
    Fallback(Key32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailIndex {
    pub mids: Vec<String>,
    pub fb: Key32,
}

#[derive(serde::Serialize)]
struct StoredIndex<'a> {
    f: Key32,
    m: &'a [String],
}

impl EmailIndex {
    pub fn new(
        message_ids: &[String],
        from: &[String],
        subject: &str,
        sent_at: &str,
        to: &[String],
    ) -> EmailIndex {
        let mut mids: Vec<String> = message_ids
            .iter()
            .map(|m| MessageId(m).normalized())
            .filter(|s| !s.is_empty())
            .collect();
        mids.sort_unstable();
        mids.dedup();
        let fb = Key32::of_fields(&[
            &EmailIndex::address_list(from),
            subject,
            sent_at,
            &EmailIndex::address_list(to),
        ]);
        EmailIndex { mids, fb }
    }

    fn address_list(addrs: &[String]) -> String {
        let mut out = String::with_capacity(addrs.iter().map(|a| a.len() + 1).sum());
        for (i, addr) in addrs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&addr.to_lowercase());
        }
        out
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&StoredIndex {
            f: self.fb,
            m: &self.mids,
        })
        .unwrap_or_default()
    }

    pub fn from_json(text: &str) -> EmailIndex {
        let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let mids = v
            .get("m")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let fb = v
            .get("f")
            .and_then(Value::as_str)
            .and_then(Key32::from_hex)
            .unwrap_or(Key32::ZERO);
        EmailIndex { mids, fb }
    }

    pub fn key(&self) -> EmailKey {
        if self.mids.is_empty() {
            EmailKey::Fallback(self.fb)
        } else {
            EmailKey::MessageId(self.mids.join(MESSAGE_ID_SEPARATOR))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    Live,
    Disposal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalGroup<B> {
    lead: LocalId,
    blob: B,
    kind: CopyKind,
    kept: SmallVec<[LocalId; 2]>,
    left_out: SmallVec<[LocalId; 1]>,
}

impl<B> LocalGroup<B> {
    pub fn lead(&self) -> LocalId {
        self.lead
    }

    pub fn kept(&self) -> &[LocalId] {
        &self.kept
    }

    pub fn left_out(&self) -> &[LocalId] {
        &self.left_out
    }

    pub fn members(&self) -> impl Iterator<Item = LocalId> + '_ {
        self.kept.iter().chain(&self.left_out).copied()
    }

    pub fn lowest(&self) -> LocalId {
        self.members().min().unwrap_or(self.lead)
    }

    fn add(&mut self, local: LocalId, kind: CopyKind) {
        match (self.kind, kind) {
            (CopyKind::Live, CopyKind::Disposal) => self.left_out.push(local),
            (CopyKind::Disposal, CopyKind::Live) => {
                self.left_out.extend(self.kept.drain(..));
                self.kept.push(local);
                self.lead = local;
                self.kind = CopyKind::Live;
            }
            _ => {
                self.lead = self.lead.min(local);
                self.kept.push(local);
            }
        }
    }
}

#[derive(Debug)]
struct Positions<B>(HashMap<B, usize>);

#[derive(Debug)]
struct KeyGroups<B> {
    groups: SmallVec<[LocalGroup<B>; 1]>,
    positions: Option<Box<Positions<B>>>,
}

impl<B> Default for KeyGroups<B> {
    fn default() -> KeyGroups<B> {
        KeyGroups {
            groups: SmallVec::new(),
            positions: None,
        }
    }
}

impl<B: Copy + Eq + Hash> KeyGroups<B> {
    fn position(&self, blob: B) -> Option<usize> {
        match &self.positions {
            Some(positions) => positions.0.get(&blob).copied(),
            None => self.groups.iter().position(|g| g.blob == blob),
        }
    }

    fn insert(&mut self, blob: B, local: LocalId, kind: CopyKind) {
        if let Some(group) = self.position(blob).and_then(|at| self.groups.get_mut(at)) {
            group.add(local, kind);
            return;
        }
        let at = self.groups.len();
        self.groups.push(LocalGroup {
            lead: local,
            blob,
            kind,
            kept: SmallVec::from_elem(local, 1),
            left_out: SmallVec::new(),
        });
        if let Some(positions) = &mut self.positions {
            positions.0.insert(blob, at);
        } else if self.groups.len() > MAX_SCANNED_GROUPS {
            let positions = self.groups.iter().enumerate();
            self.positions = Some(Box::new(Positions(
                positions.map(|(at, g)| (g.blob, at)).collect(),
            )));
        }
    }
}

#[derive(Debug)]
pub struct LocalGroups<B> {
    by_key: HashMap<EmailKey, KeyGroups<B>>,
}

impl<B> Default for LocalGroups<B> {
    fn default() -> LocalGroups<B> {
        LocalGroups {
            by_key: HashMap::new(),
        }
    }
}

impl<B: Copy + Eq + Hash> LocalGroups<B> {
    pub fn insert(&mut self, key: EmailKey, blob: B, local: LocalId, kind: CopyKind) {
        self.by_key
            .entry(key)
            .or_default()
            .insert(blob, local, kind);
    }

    pub fn contains(&self, key: &EmailKey, blob: B) -> bool {
        self.by_key
            .get(key)
            .is_some_and(|bucket| bucket.position(blob).is_some())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&EmailKey, &[LocalGroup<B>])> {
        self.by_key
            .iter()
            .map(|(key, bucket)| (key, bucket.groups.as_slice()))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/keys/tests.rs"]
mod tests;
