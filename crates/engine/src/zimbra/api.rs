/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::sync::keywords::{Keywords, SystemKeyword};
use crate::zimbra::client::ZimbraClient;
use crate::zimbra::error::ZimbraError;
use crate::zimbra::soap::{GET_FOLDER, SEARCH};

pub const MESSAGES: &str = "message";
pub const DOCUMENTS: &str = "document";
pub const DATE_ASC: &str = "dateAsc";
const ITEM_SEPARATOR: char = ':';
const TAG_SEPARATOR: char = ',';
const IN_FOLDER: &str = "inid:";
pub const PAGE: u32 = 1000;
pub const MAX_HITS: usize = 10_000_000;

#[derive(Clone)]
pub struct ZimbraApi {
    client: ZimbraClient,
    account: Box<str>,
}

impl ZimbraApi {
    pub fn new(client: ZimbraClient, account: &str) -> ZimbraApi {
        ZimbraApi {
            client,
            account: account.into(),
        }
    }

    pub fn client(&self) -> &ZimbraClient {
        &self.client
    }

    pub fn folders(&self) -> Result<FolderAnswer, ZimbraError> {
        self.client.soap(GET_FOLDER, &FolderQuery {}, &self.account)
    }

    pub fn for_each_hit(
        &self,
        folder: &str,
        seen: &mut usize,
        each: &mut dyn FnMut(Hit),
    ) -> Result<(), ZimbraError> {
        self.search(folder, MESSAGES, seen, &mut |page| {
            let found = page.messages.len();
            page.messages.into_iter().for_each(&mut *each);
            found
        })
    }

    pub fn for_each_document(
        &self,
        folder: &str,
        seen: &mut usize,
        each: &mut dyn FnMut(Document),
    ) -> Result<(), ZimbraError> {
        self.search(folder, DOCUMENTS, seen, &mut |page| {
            let found = page.documents.len();
            page.documents.into_iter().for_each(&mut *each);
            found
        })
    }

    fn search(
        &self,
        folder: &str,
        types: &'static str,
        seen: &mut usize,
        take: &mut dyn FnMut(SearchAnswer) -> usize,
    ) -> Result<(), ZimbraError> {
        let mut query = String::with_capacity(IN_FOLDER.len() + folder.len());
        let _ = write!(query, "{IN_FOLDER}{folder}");
        let mut offset = 0usize;
        loop {
            self.client.cancel().poll()?;
            let page: SearchAnswer = self.client.soap(
                SEARCH,
                &SearchQuery {
                    query: &query,
                    types,
                    limit: PAGE,
                    offset,
                    sort_by: DATE_ASC,
                },
                &self.account,
            )?;
            let more = page.more;
            let found = take(page);
            *seen = seen.saturating_add(found);
            if *seen > MAX_HITS {
                return Err(ZimbraError::Malformed(format!(
                    "more than {MAX_HITS} {types} items listed"
                )));
            }
            if !more {
                return Ok(());
            }
            if found == 0 {
                return Err(ZimbraError::Malformed(format!(
                    "folder {folder}: an empty page at offset {offset} claims more"
                )));
            }
            offset += found;
        }
    }

    pub fn raw(&self, id: &str) -> Result<Vec<u8>, ZimbraError> {
        self.client.raw(&self.account, id)
    }
}

#[derive(Serialize)]
pub struct FolderQuery {}

#[derive(Debug, Default, Deserialize)]
pub struct FolderAnswer {
    #[serde(default, rename = "folder")]
    pub folders: Vec<Folder>,
}

#[derive(Debug, Deserialize)]
pub struct Folder {
    pub id: Box<str>,
    #[serde(default)]
    pub name: Box<str>,
    #[serde(default)]
    pub view: Option<Box<str>>,
    #[serde(default, rename = "folder")]
    pub folders: Vec<Folder>,
}

#[derive(Serialize)]
pub struct SearchQuery<'a> {
    pub query: &'a str,
    pub types: &'static str,
    pub limit: u32,
    pub offset: usize,
    #[serde(rename = "sortBy")]
    pub sort_by: &'static str,
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchAnswer {
    #[serde(default, rename = "m")]
    pub messages: Vec<Hit>,
    #[serde(default, rename = "doc")]
    pub documents: Vec<Document>,
    #[serde(default)]
    pub more: bool,
}

#[derive(Debug, Deserialize)]
pub struct Document {
    pub id: Box<str>,
    #[serde(default)]
    pub name: Box<str>,
    #[serde(default, rename = "ct")]
    pub media_type: Option<Box<str>>,
    #[serde(default, rename = "cd")]
    pub created_ms: Option<i64>,
    #[serde(default, rename = "d")]
    pub modified_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct Hit {
    pub id: Box<str>,
    #[serde(default, rename = "f")]
    pub flags: Box<str>,
    #[serde(default, rename = "tn")]
    pub tags: Box<str>,
    #[serde(default, rename = "d")]
    pub date_ms: Option<i64>,
}

pub fn item_id(id: &str) -> &str {
    id.rsplit_once(ITEM_SEPARATOR).map_or(id, |(_, item)| item)
}

impl Folder {
    pub fn item_id(&self) -> &str {
        item_id(&self.id)
    }
}

impl Hit {
    pub fn keywords(&self) -> Keywords {
        let mut keywords = Keywords::new();
        let mut seen = true;
        for flag in self.flags.chars() {
            let keyword = match flag {
                'u' => {
                    seen = false;
                    continue;
                }
                'f' => SystemKeyword::Flagged,
                'r' => SystemKeyword::Answered,
                'w' => SystemKeyword::Forwarded,
                'd' => SystemKeyword::Draft,
                _ => continue,
            };
            keywords.push_system(keyword);
        }
        if seen {
            keywords.push_system(SystemKeyword::Seen);
        }
        for tag in self
            .tags
            .split(TAG_SEPARATOR)
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
        {
            keywords.push_category(tag);
        }
        keywords.sort();
        keywords
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/zimbra/api/tests.rs"]
mod tests;
