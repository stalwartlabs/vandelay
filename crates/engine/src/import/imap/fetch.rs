/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::imap::response::{Untagged, Value};

#[derive(Debug, Default, Clone)]
pub struct FetchAttrs {
    pub uid: Option<u32>,
    pub flags: Vec<String>,
    pub internaldate: Option<String>,
    pub size: Option<u64>,
    pub labels: Option<Vec<String>>,
    pub body: Option<Vec<u8>>,
}

#[derive(Clone, Copy)]
enum FetchItem {
    Uid,
    Flags,
    InternalDate,
    Size,
    Labels,
    Body,
}

impl FetchAttrs {
    pub fn from_untagged(u: Untagged) -> Option<FetchAttrs> {
        let Untagged::Fetch { items, .. } = u else {
            return None;
        };
        let mut out = FetchAttrs::default();
        for (name, value) in items {
            let Some(item) = hashify::map!(name.as_bytes(), FetchItem,
                "UID" => FetchItem::Uid,
                "FLAGS" => FetchItem::Flags,
                "INTERNALDATE" => FetchItem::InternalDate,
                "RFC822.SIZE" => FetchItem::Size,
                "X-GM-LABELS" => FetchItem::Labels,
                "BODY[]" => FetchItem::Body,
                "RFC822" => FetchItem::Body,
            ) else {
                continue;
            };
            match (item, value) {
                (FetchItem::Uid, Value::Number(n)) => out.uid = u32::try_from(n).ok(),
                (FetchItem::Flags, Value::List(items)) => {
                    out.flags = items
                        .into_iter()
                        .filter_map(|v| match v {
                            Value::Atom(s) | Value::Str(s) => Some(s),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        })
                        .collect();
                }
                (FetchItem::InternalDate, Value::Atom(s) | Value::Str(s)) => {
                    out.internaldate = Some(s);
                }
                (FetchItem::Size, value) => out.size = value.as_number(),
                (FetchItem::Labels, Value::List(items)) => {
                    out.labels = Some(
                        items
                            .into_iter()
                            .filter_map(|v| match v {
                                Value::Atom(s) | Value::Str(s) => Some(s),
                                Value::Number(n) => Some(n.to_string()),
                                Value::Bytes(b) => String::from_utf8(b).ok(),
                                Value::Nil | Value::List(_) => None,
                            })
                            .collect(),
                    );
                }
                (FetchItem::Labels, Value::Nil) => out.labels = Some(Vec::new()),
                (FetchItem::Body, Value::Bytes(b)) => out.body = Some(b),
                (FetchItem::Body, Value::Str(s)) => out.body = Some(s.into_bytes()),
                (FetchItem::Body, _) => out.body = None,
                _ => {}
            }
        }
        Some(out)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/imap/fetch/tests.rs"]
mod tests;
