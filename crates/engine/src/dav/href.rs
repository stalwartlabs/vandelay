/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use encodify::hex::decode_pair;
use url::Url;

use crate::net::encode::{Percent, SafeSet};
use crate::net::http::LoggedUrl;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Href(String);

impl Href {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    pub fn from_normalised(s: String) -> Href {
        Href(s)
    }
}

impl AsRef<str> for Href {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HrefError {
    #[error("invalid base URL {:?}: {source}", LoggedUrl(url).to_string())]
    InvalidBase {
        url: String,
        #[source]
        source: url::ParseError,
    },
    #[error("invalid href {:?} relative to {:?}: {source}", LoggedUrl(href).to_string(), LoggedUrl(base).to_string())]
    InvalidHref {
        href: String,
        base: String,
        #[source]
        source: url::ParseError,
    },
}

impl Href {
    pub fn parse(base: &str, raw: &str) -> Result<Href, HrefError> {
        let resolved = Href::resolve(base, raw.trim())?;
        Ok(Href::from_url(&resolved))
    }

    pub fn resolve(base: &str, reference: &str) -> Result<Url, HrefError> {
        Href::base(base)?
            .join(reference)
            .map_err(|e| HrefError::InvalidHref {
                href: reference.to_owned(),
                base: base.to_owned(),
                source: e,
            })
    }

    pub fn from_url(url: &Url) -> Href {
        let path = match url.path() {
            "" => "/",
            path => path,
        };
        let decoded = Href::decode(path);
        Href(Percent::encode(&decoded, SafeSet::Path))
    }

    pub fn to_absolute(&self, base: &str) -> Result<String, HrefError> {
        Href::join_absolute(base, &self.0)
    }

    pub fn join_absolute(base: &str, path: &str) -> Result<String, HrefError> {
        let mut absolute = Href::base(base)?;
        absolute.set_fragment(None);
        absolute.set_query(None);
        absolute.set_path(path);
        Ok(absolute.into())
    }

    pub fn last_component(&self) -> String {
        let trimmed = self.0.trim_end_matches('/');
        let tail = trimmed.rsplit_once('/').map_or(trimmed, |(_, tail)| tail);
        Href::decode(tail)
    }

    pub fn parent(&self) -> Href {
        let trimmed = self.0.trim_end_matches('/');
        match trimmed.rsplit_once('/') {
            Some((parent, _)) => {
                let mut out = String::with_capacity(parent.len() + 1);
                out.push_str(parent);
                out.push('/');
                Href(out)
            }
            None => Href("/".to_owned()),
        }
    }

    fn base(base: &str) -> Result<Url, HrefError> {
        Url::parse(base).map_err(|e| HrefError::InvalidBase {
            url: base.to_owned(),
            source: e,
        })
    }

    fn decode(s: &str) -> String {
        let mut buf: Vec<u8> = Vec::with_capacity(s.len());
        let mut rest = s.as_bytes();
        while let [first, tail @ ..] = rest {
            if let (b'%', [high, low, after @ ..]) = (first, tail)
                && let Some(byte) = decode_pair(*high, *low)
            {
                buf.push(byte);
                rest = after;
                continue;
            }
            buf.push(*first);
            rest = tail;
        }
        match String::from_utf8(buf) {
            Ok(decoded) => decoded,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/dav/href/tests.rs"]
mod tests;
