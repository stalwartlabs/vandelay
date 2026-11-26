/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use mail_parser::{AddressList, HeaderName, HeaderValue, Message, MessageParser};

use crate::sync::keys::EmailIndex;
use crate::sync::keywords::Keywords;

#[derive(Debug, Clone)]
pub struct EmailMeta {
    pub index: EmailIndex,
    pub date: Option<String>,
}

impl EmailMeta {
    pub fn from_blob(bytes: &[u8]) -> EmailMeta {
        MessageParser::default()
            .parse(bytes)
            .map_or_else(EmailMeta::empty, |m| EmailMeta::from_message(&m))
    }

    pub fn with_mime_keywords(bytes: &[u8], keywords: &mut Keywords) -> EmailMeta {
        let Some(m) = MessageParser::default().parse(bytes) else {
            return EmailMeta::empty();
        };
        keywords.push_mime_header(&m);
        EmailMeta::from_message(&m)
    }

    pub fn add_mime_keywords(bytes: &[u8], keywords: &mut Keywords) {
        if let Some(m) = MessageParser::default().parse_headers(bytes) {
            keywords.push_mime_header(&m);
        }
    }

    fn empty() -> EmailMeta {
        EmailMeta {
            index: EmailIndex::new(&[], &[], "", "", &[]),
            date: None,
        }
    }

    fn from_message(m: &Message<'_>) -> EmailMeta {
        let mut mids: Vec<String> = Vec::new();
        for header in m.headers().all(HeaderName::MessageId) {
            if let HeaderValue::TextList(ids) = header.value() {
                mids.extend(ids.iter().map(str::to_owned));
            }
        }
        let date = m.date().map(|d| d.to_rfc3339());
        let index = EmailIndex::new(
            &mids,
            &EmailMeta::addresses(m.from()),
            m.subject().unwrap_or(""),
            date.as_deref().unwrap_or(""),
            &EmailMeta::addresses(m.to()),
        );
        EmailMeta { index, date }
    }

    fn addresses(list: Option<AddressList<'_>>) -> Vec<String> {
        list.map_or_else(Vec::new, |list| {
            list.mailboxes()
                .filter_map(|mailbox| mailbox.address().map(str::to_owned))
                .collect()
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/emailmeta/tests.rs"]
mod tests;
