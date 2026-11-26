/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::collections::HashSet;

use encodify::base64::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::gmail::client::GmailClient;
use crate::gmail::error::GmailError;
use crate::net::encode::{Percent, SafeSet};

pub const DEFAULT_API_BASE: &str = "https://gmail.googleapis.com/gmail/v1";

const INBOX: &str = "INBOX";
const SYSTEM_LABEL: &str = "system";
const MAX_PAGES: usize = 100_000;
const LIST_QUERY: &str = "/messages?maxResults=500&includeSpamTrash=true";

#[derive(Clone)]
pub struct GmailApi {
    client: GmailClient,
    user: Box<str>,
    base: Box<str>,
}

#[derive(Debug, Deserialize)]
pub struct Label {
    pub id: Box<str>,
    pub name: Box<str>,
    #[serde(rename = "type")]
    kind: Option<Box<str>>,
}

impl Label {
    pub fn is_user(&self) -> bool {
        self.kind.as_deref() != Some(SYSTEM_LABEL)
    }
}

#[derive(Debug)]
pub struct RawMessage {
    pub internal_date_ms: Option<i64>,
    pub bytes: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    messages_total: u64,
}

#[derive(Deserialize)]
struct LabelList {
    labels: Vec<Label>,
    error: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct MessageRef<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessagePage<'a> {
    #[serde(borrow)]
    messages: Option<Vec<MessageRef<'a>>>,
    next_page_token: Option<Box<str>>,
    result_size_estimate: Option<u64>,
    error: Option<IgnoredAny>,
}

impl MessagePage<'_> {
    fn is_complete(&self, first: bool) -> bool {
        self.error.is_none()
            && (self.messages.is_some()
                || self
                    .result_size_estimate
                    .is_some_and(|size| size == 0 || !first || self.next_page_token.is_some()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBody<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
    #[serde(borrow)]
    raw: Cow<'a, str>,
    internal_date: Option<Box<str>>,
}

impl GmailApi {
    pub fn new(client: GmailClient, api_base: &str, user: &str) -> GmailApi {
        let api_base = api_base.trim_end_matches('/');
        let mut base = String::with_capacity(api_base.len() + "/users/".len() + user.len());
        base.push_str(api_base);
        base.push_str("/users/");
        Percent::encode_into(&mut base, user, SafeSet::Unreserved);
        GmailApi {
            client,
            user: user.into(),
            base: base.into_boxed_str(),
        }
    }

    pub fn client(&self) -> &GmailClient {
        &self.client
    }

    pub fn messages_total(&self) -> Result<u64, GmailError> {
        let body = match self.read(&self.url("/profile")) {
            Err(GmailError::NotFound) => {
                return Err(GmailError::NoMailbox(self.user.to_string()));
            }
            body => body?,
        };
        let profile: Profile = GmailApi::parse(&body, "profile")?;
        Ok(profile.messages_total)
    }

    pub fn labels(&self) -> Result<Vec<Label>, GmailError> {
        let body = self.read(&self.url("/labels"))?;
        let list: LabelList = GmailApi::parse(&body, "label list")?;
        if list.error.is_some() || !list.labels.iter().any(|label| &*label.id == INBOX) {
            return Err(GmailError::Malformed("incomplete label list".to_owned()));
        }
        Ok(list.labels)
    }

    pub fn for_each_id(
        &self,
        label: Option<&str>,
        each: &mut dyn FnMut(&str),
    ) -> Result<(), GmailError> {
        let mut url = self.url(LIST_QUERY);
        if let Some(label) = label {
            url.push_str("&labelIds=");
            Percent::encode_into(&mut url, label, SafeSet::Unreserved);
        }
        let unpaged = url.len();
        let mut tokens: HashSet<Box<str>> = HashSet::new();
        loop {
            let body = self.read(&url)?;
            let page: MessagePage<'_> = GmailApi::parse(&body, "message list")?;
            if !page.is_complete(tokens.is_empty()) {
                return Err(GmailError::Malformed("incomplete message list".to_owned()));
            }
            for message in page.messages.iter().flatten() {
                if message.id.bytes().all(|byte| byte == b'.') {
                    return Err(GmailError::Malformed(
                        "message list with an unusable id".to_owned(),
                    ));
                }
                each(&message.id);
            }
            let Some(token) = page.next_page_token else {
                return Ok(());
            };
            url.truncate(unpaged);
            url.push_str("&pageToken=");
            Percent::encode_into(&mut url, &token, SafeSet::Unreserved);
            if tokens.len() >= MAX_PAGES || !tokens.insert(token) {
                return Err(GmailError::Malformed(
                    "message list does not end".to_owned(),
                ));
            }
        }
    }

    pub fn raw(&self, id: &str) -> Result<RawMessage, GmailError> {
        let mut url = self.url("/messages/");
        Percent::encode_into(&mut url, id, SafeSet::Unreserved);
        url.push_str("?format=raw");
        let body = self.read(&url)?;
        let message: RawBody<'_> = GmailApi::parse(&body, "message")?;
        if message.id != id {
            return Err(GmailError::Malformed(format!(
                "asked for message {id}, got another"
            )));
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(message.raw.trim_end_matches('='))
            .map_err(|err| GmailError::Malformed(format!("raw of message {id}: {err}")))?;
        if bytes.is_empty() {
            return Err(GmailError::Malformed(format!("message {id} is empty")));
        }
        Ok(RawMessage {
            internal_date_ms: message.internal_date.and_then(|date| date.parse().ok()),
            bytes,
        })
    }

    fn read(&self, url: &str) -> Result<Vec<u8>, GmailError> {
        self.client.cancel().poll()?;
        self.client.get(url)
    }

    fn url(&self, suffix: &str) -> String {
        let mut url = String::with_capacity(self.base.len() + suffix.len());
        url.push_str(&self.base);
        url.push_str(suffix);
        url
    }

    fn parse<'a, T: Deserialize<'a>>(body: &'a [u8], what: &str) -> Result<T, GmailError> {
        serde_json::from_slice(body).map_err(|err| GmailError::Malformed(format!("{what}: {err}")))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/gmail/api/tests.rs"]
mod tests;
