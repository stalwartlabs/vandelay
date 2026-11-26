/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use encodify::base64::STANDARD;
use serde_json::{Map, Value};

use crate::jmap::error::JmapError;
use crate::net::encode::{Percent, SafeSet};

pub const SENTINEL_KEY: &str = "@blob";

const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";
const MEDIA_TYPE_KEYS: [&str; 2] = ["mediaType", "contentType"];
const DATA_URI_OVERHEAD: usize = "data:;base64,".len();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineShape {
    JsContactResource,
    JsCalendarLink,
}

impl InlineShape {
    fn uri_key(self) -> &'static str {
        match self {
            InlineShape::JsContactResource => "uri",
            InlineShape::JsCalendarLink => "href",
        }
    }
}

pub struct BlobRefs<'a>(pub &'a mut Value);

impl BlobRefs<'_> {
    pub fn to_sentinels<F>(self, mut resolve: F) -> Result<(), BlobWalkError>
    where
        F: FnMut(&str) -> Result<i64, BlobWalkError>,
    {
        BlobRefs::walk_import(self.0, &mut resolve)
    }

    pub fn to_data_uris<F>(self, shape: InlineShape, mut fetch: F) -> Result<(), BlobWalkError>
    where
        F: FnMut(i64) -> Result<Vec<u8>, BlobWalkError>,
    {
        BlobRefs::walk_inline(self.0, shape, &mut fetch)
    }

    fn walk_import<F>(value: &mut Value, resolve: &mut F) -> Result<(), BlobWalkError>
    where
        F: FnMut(&str) -> Result<i64, BlobWalkError>,
    {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(blob_id)) = map.remove("blobId") {
                    let local = resolve(&blob_id)?;
                    map.insert(SENTINEL_KEY.to_owned(), Value::from(local));
                }
                for child in map.values_mut() {
                    BlobRefs::walk_import(child, resolve)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    BlobRefs::walk_import(item, resolve)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn walk_inline<F>(
        value: &mut Value,
        shape: InlineShape,
        fetch: &mut F,
    ) -> Result<(), BlobWalkError>
    where
        F: FnMut(i64) -> Result<Vec<u8>, BlobWalkError>,
    {
        match value {
            Value::Object(map) => {
                if let Some(sentinel) = map.remove(SENTINEL_KEY) {
                    let local_id = sentinel.as_i64().ok_or(BlobWalkError::MalformedSentinel)?;
                    let bytes = fetch(local_id)?;
                    let uri = BlobRefs::data_uri(map, &bytes);
                    map.insert(shape.uri_key().to_owned(), Value::String(uri));
                }
                for child in map.values_mut() {
                    BlobRefs::walk_inline(child, shape, fetch)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    BlobRefs::walk_inline(item, shape, fetch)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn data_uri(map: &Map<String, Value>, bytes: &[u8]) -> String {
        let media_type = MEDIA_TYPE_KEYS
            .iter()
            .find_map(|k| {
                map.get(*k)
                    .and_then(Value::as_str)
                    .and_then(BlobRefs::uri_media_type)
            })
            .unwrap_or_else(|| DEFAULT_MEDIA_TYPE.to_owned());
        let mut uri = String::with_capacity(
            DATA_URI_OVERHEAD + media_type.len() + STANDARD.encoded_len(bytes.len()),
        );
        uri.push_str("data:");
        uri.push_str(&media_type);
        uri.push_str(";base64,");
        STANDARD.encode_append(bytes, &mut uri);
        uri
    }

    fn uri_media_type(raw: &str) -> Option<String> {
        let mut parts = raw.split(';').map(str::trim);
        let essence = parts.next()?;
        let (ty, subtype) = essence.split_once('/')?;
        if ty.is_empty() || subtype.is_empty() || subtype.contains('/') {
            return None;
        }
        let mut out = String::with_capacity(raw.len());
        Percent::encode_into(&mut out, essence, SafeSet::MediaTypeUri);
        for parameter in parts.filter(|p| !p.is_empty()) {
            out.push(';');
            Percent::encode_into(&mut out, parameter, SafeSet::MediaTypeUri);
        }
        Some(out)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BlobWalkError {
    #[error("malformed @blob sentinel: expected integer local id")]
    MalformedSentinel,
    #[error("blob resolver failed: {0}")]
    Resolver(Box<JmapError>),
}

impl BlobWalkError {
    pub fn resolver(source: JmapError) -> BlobWalkError {
        BlobWalkError::Resolver(Box::new(source))
    }

    pub fn into_source(self) -> JmapError {
        match self {
            BlobWalkError::Resolver(source) => *source,
            other => JmapError::Blob(other),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/jmap/blob/tests.rs"]
mod tests;
