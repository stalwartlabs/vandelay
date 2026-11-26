/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::iter;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use vandelay_engine::logging::BodyTrace;
use vandelay_engine::net::encode::{Percent, SafeSet};
use zeroize::Zeroizing;

use super::{Call, ENCODED_DOT, Method, Payload, Request, RestClient, RestError, RestResponse};

impl<'a> Call<'a> {
    pub(super) fn new(
        client: &'a RestClient,
        method: Method,
        url: String,
        query: String,
    ) -> Call<'a> {
        Call {
            client,
            method,
            url,
            query,
            headers: SmallVec::new(),
            body: Payload::Empty,
            trace: BodyTrace::Show,
            malformed: false,
            accept: None,
        }
    }

    pub fn segment(mut self, segment: &str) -> Call<'a> {
        self.url.push('/');
        match segment {
            "" => self.malformed = true,
            "." | ".." => self.url.extend(iter::repeat_n(ENCODED_DOT, segment.len())),
            _ => Percent::encode_into(&mut self.url, segment, SafeSet::Unreserved),
        }
        self
    }

    pub fn query(mut self, key: &'static str, value: &str) -> Call<'a> {
        if !self.query.is_empty() {
            self.query.push('&');
        }
        self.query.push_str(key);
        self.query.push('=');
        Percent::encode_into(&mut self.query, value, SafeSet::Unreserved);
        self
    }

    pub fn header(mut self, name: &'static str, value: &'a str) -> Call<'a> {
        self.headers.push((name, value));
        self
    }

    pub fn json<T: Serialize + ?Sized>(mut self, value: &T) -> Call<'a> {
        self.body = match serde_json::to_vec(value) {
            Ok(body) => Payload::Json(Zeroizing::new(body)),
            Err(error) => Payload::Invalid(error.to_string().into()),
        };
        self
    }

    pub fn redacted(mut self) -> Call<'a> {
        self.trace = BodyTrace::Redact;
        self
    }

    pub fn accept(mut self, status: u16) -> Call<'a> {
        self.accept = Some(status);
        self
    }

    pub fn send(self) -> Result<RestResponse, RestError> {
        let Call {
            client,
            method,
            mut url,
            query,
            headers,
            body,
            trace,
            malformed,
            accept,
        } = self;
        if malformed {
            return Err(RestError::Url(url.into()));
        }
        if !query.is_empty() {
            url.push('?');
            url.push_str(&query);
        }
        let body = match body {
            Payload::Empty => None,
            Payload::Json(body) => Some(body),
            Payload::Invalid(error) => {
                return Err(RestError::Body {
                    request: method.label(&url),
                    error,
                });
            }
        };
        let received = client.execute(&Request {
            method,
            url: &url,
            headers: &headers,
            body: body.as_deref().map(Vec::as_slice),
            trace,
            accept,
        })?;
        Ok(RestResponse {
            method,
            url,
            status: received.status,
            body: received.body,
            content_type: received.content_type,
            trace,
        })
    }

    pub fn fetch<T: DeserializeOwned>(self) -> Result<T, RestError> {
        self.send()?.json()
    }
}

impl RestResponse {
    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }

    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    pub fn label(&self) -> Box<str> {
        self.method.label(&self.url)
    }

    pub fn json<'a, T: Deserialize<'a>>(&'a self) -> Result<T, RestError> {
        serde_json::from_slice(&self.body).map_err(|error| RestError::Malformed {
            request: self.method.label(&self.url),
            error: match self.trace {
                BodyTrace::Show => error.to_string().into(),
                BodyTrace::Redact => format!(
                    "{:?} error at line {} column {}",
                    error.classify(),
                    error.line(),
                    error.column()
                )
                .into(),
            },
        })
    }
}
