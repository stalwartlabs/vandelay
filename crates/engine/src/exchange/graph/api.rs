/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::{self, Write};
use std::mem;

use serde_json::Value;

use crate::exchange::graph::client::GraphClient;
use crate::exchange::graph::error::GraphError;
use crate::net::encode::SafeSet;

pub const DEFAULT_API_BASE: &str = "https://graph.microsoft.com/v1.0";

pub const PREFER_TIMEZONE_UTC: &str = "outlook.timezone=\"UTC\"";
pub const PREFER_BODY_TEXT: &str = "outlook.body-content-type=\"text\"";
pub const PREFER_BODY_HTML: &str = "outlook.body-content-type=\"html\"";

pub const EXCEPTION_SELECT: &str = "id,type,seriesMasterId,originalStart,iCalUId,subject,body,\
     start,end,isAllDay,isCancelled,isDraft,sensitivity,importance,showAs,categories,locations,\
     organizer,attendees,createdDateTime,lastModifiedDateTime,isReminderOn,\
     reminderMinutesBeforeStart,originalStartTimeZone";

pub const EXCEPTION_WINDOW_MAX_DAYS: i64 = 1825;

pub const DRIVE_ITEM_SELECT: &str =
    "id,name,size,folder,file,package,remoteItem,createdDateTime,lastModifiedDateTime";

const MAX_LIST_PAGES: usize = 1_000_000;

const NEXT_LINK: &str = "@odata.nextLink";
const VALUE: &str = "value";
const ERROR: &str = "error";

pub const MESSAGE_STATE_SELECT: &str = "id,isRead,isDraft,flag,categories,receivedDateTime";

#[derive(Debug, Clone)]
pub struct Endpoints {
    base: Box<str>,
}

#[derive(Clone, Copy)]
struct Segment<'a>(&'a str);

impl fmt::Display for Segment<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0.bytes() {
            if SafeSet::Unreserved.contains(byte) {
                f.write_char(char::from(byte))?;
            } else {
                write!(f, "%{byte:02X}")?;
            }
        }
        Ok(())
    }
}

impl Endpoints {
    pub fn for_me(api_base: &str) -> Endpoints {
        Endpoints {
            base: format!("{}/me", api_base.trim_end_matches('/')).into_boxed_str(),
        }
    }

    pub fn for_user(api_base: &str, user_id: &str) -> Endpoints {
        Endpoints {
            base: format!(
                "{}/users/{}",
                api_base.trim_end_matches('/'),
                Segment(user_id)
            )
            .into_boxed_str(),
        }
    }

    pub fn me_or_user(&self) -> &str {
        &self.base
    }

    pub fn mail_folders_root(&self, top: usize) -> String {
        format!(
            "{}/mailFolders?$top={top}&includeHiddenFolders=true",
            self.me_or_user()
        )
    }

    pub fn mail_folder_child_folders(&self, folder_id: &str, top: usize) -> String {
        format!(
            "{}/mailFolders/{}/childFolders?$top={top}&includeHiddenFolders=true",
            self.me_or_user(),
            Segment(folder_id)
        )
    }

    pub fn folder_messages_ids(&self, folder_id: &str, top: usize) -> String {
        format!(
            "{}/mailFolders/{}/messages?$top={top}&$select={MESSAGE_STATE_SELECT}",
            self.me_or_user(),
            Segment(folder_id)
        )
    }

    pub fn message_mime(&self, message_id: &str) -> String {
        format!(
            "{}/messages/{}/$value",
            self.me_or_user(),
            Segment(message_id)
        )
    }

    pub fn well_known_folder(&self, well_known: &str) -> String {
        format!(
            "{}/mailFolders/{}?$select=id",
            self.me_or_user(),
            well_known
        )
    }

    pub fn calendars(&self, top: usize) -> String {
        format!("{}/calendars?$top={top}", self.me_or_user())
    }

    pub fn calendar_events_ids(&self, calendar_id: &str, top: usize) -> String {
        format!(
            "{}/calendars/{}/events?$top={top}&$select=id,type,seriesMasterId",
            self.me_or_user(),
            Segment(calendar_id)
        )
    }

    pub fn event(&self, event_id: &str) -> String {
        format!("{}/events/{}", self.me_or_user(), Segment(event_id))
    }

    pub fn calendar_exceptions(
        &self,
        calendar_id: &str,
        window_start: &str,
        window_end: &str,
        top: usize,
    ) -> String {
        format!(
            "{}/calendars/{}/calendarView?startDateTime={window_start}&endDateTime={window_end}\
             &$filter=type%20eq%20%27exception%27&$top={top}&$select={EXCEPTION_SELECT}",
            self.me_or_user(),
            Segment(calendar_id)
        )
    }

    pub fn drive_root(&self) -> String {
        format!("{}/drive/root?$select=id,name", self.me_or_user())
    }

    pub fn drive_children(&self, item_id: &str, top: usize) -> String {
        format!(
            "{}/drive/items/{}/children?$top={top}&$select={DRIVE_ITEM_SELECT}",
            self.me_or_user(),
            Segment(item_id)
        )
    }

    pub fn drive_item_content(&self, item_id: &str) -> String {
        format!(
            "{}/drive/items/{}/content",
            self.me_or_user(),
            Segment(item_id)
        )
    }

    pub fn calendar_occurrences(
        &self,
        calendar_id: &str,
        window_start: &str,
        window_end: &str,
        top: usize,
    ) -> String {
        format!(
            "{}/calendars/{}/calendarView?startDateTime={window_start}&endDateTime={window_end}\
             &$filter=type%20eq%20%27occurrence%27&$top={top}\
             &$select=id,type,seriesMasterId,start,originalStartTimeZone",
            self.me_or_user(),
            Segment(calendar_id)
        )
    }

    pub fn contact_folders(&self, top: usize) -> String {
        format!("{}/contactFolders?$top={top}", self.me_or_user())
    }

    pub fn default_contact_folder(&self) -> String {
        format!("{}/contactFolders/contacts", self.me_or_user())
    }

    pub fn contact_folder(&self, folder_id: &str) -> String {
        format!(
            "{}/contactFolders/{}",
            self.me_or_user(),
            Segment(folder_id)
        )
    }

    pub fn any_contact_parent(&self) -> String {
        format!(
            "{}/contacts?$top=1&$select=id,parentFolderId",
            self.me_or_user()
        )
    }

    pub fn contact_folder_children(&self, folder_id: &str, top: usize) -> String {
        format!(
            "{}/contactFolders/{}/childFolders?$top={top}",
            self.me_or_user(),
            Segment(folder_id)
        )
    }

    pub fn contact_folder_contacts_ids(&self, folder_id: &str, top: usize) -> String {
        format!(
            "{}/contactFolders/{}/contacts?$top={top}&$select=id",
            self.me_or_user(),
            Segment(folder_id)
        )
    }

    pub fn contact(&self, contact_id: &str) -> String {
        format!("{}/contacts/{}", self.me_or_user(), Segment(contact_id))
    }

    pub fn contact_photo(&self, contact_id: &str) -> String {
        format!(
            "{}/contacts/{}/photo/$value",
            self.me_or_user(),
            Segment(contact_id)
        )
    }

    pub fn event_attachments(&self, event_id: &str) -> String {
        format!(
            "{}/events/{}/attachments",
            self.me_or_user(),
            Segment(event_id)
        )
    }

    pub fn event_attachment_content(&self, event_id: &str, attachment_id: &str) -> String {
        format!(
            "{}/events/{}/attachments/{}/$value",
            self.me_or_user(),
            Segment(event_id),
            Segment(attachment_id)
        )
    }

    pub fn mailbox_settings_timezone(&self) -> String {
        format!("{}/mailboxSettings?$select=timeZone", self.me_or_user())
    }

    pub fn me_select_id_upn(&self) -> String {
        format!(
            "{}?$select=id,userPrincipalName,displayName,mail",
            self.me_or_user()
        )
    }
}

impl GraphClient {
    pub fn paged_collect<F>(
        &self,
        initial_url: &str,
        prefer: &[&str],
        mut on_page: F,
    ) -> Result<(), GraphError>
    where
        F: FnMut(Value) -> Result<(), GraphError>,
    {
        let mut url = Cow::Borrowed(initial_url);
        let mut trail = PageTrail::new(initial_url, MAX_LIST_PAGES);
        loop {
            let mut body = self.get_json_with_prefer(&url, prefer)?;
            let next = match body.get_mut(NEXT_LINK) {
                Some(Value::String(next)) => Some(mem::take(next)),
                _ => None,
            };
            on_page(body)?;
            let Some(next) = next else {
                return Ok(());
            };
            trail.follow(&next)?;
            url = Cow::Owned(next);
        }
    }

    pub fn collect_all_ids(
        &self,
        initial_url: &str,
        prefer: &[&str],
    ) -> Result<Vec<String>, GraphError> {
        let mut out = Vec::new();
        self.paged_items(initial_url, prefer, |items| {
            out.extend(
                items
                    .iter_mut()
                    .filter_map(|item| match item.get_mut("id") {
                        Some(Value::String(id)) => Some(mem::take(id)),
                        _ => None,
                    }),
            );
        })?;
        Ok(out)
    }

    pub fn collect_all_values(
        &self,
        initial_url: &str,
        prefer: &[&str],
    ) -> Result<Vec<Value>, GraphError> {
        let mut out = Vec::new();
        self.collect_values_into(initial_url, prefer, &mut out)?;
        Ok(out)
    }

    pub(crate) fn collect_values_into(
        &self,
        initial_url: &str,
        prefer: &[&str],
        out: &mut Vec<Value>,
    ) -> Result<(), GraphError> {
        self.paged_items(initial_url, prefer, |items| out.append(items))
    }

    pub(crate) fn first_entry(&self, url: &str) -> Result<Option<Value>, GraphError> {
        let mut page = self.get_json(url)?;
        ListPage(&page).check()?;
        Ok(match page.get_mut(VALUE) {
            Some(Value::Array(items)) => items.first_mut().map(mem::take),
            _ => None,
        })
    }

    fn paged_items(
        &self,
        initial_url: &str,
        prefer: &[&str],
        mut on_items: impl FnMut(&mut Vec<Value>),
    ) -> Result<(), GraphError> {
        self.paged_collect(initial_url, prefer, |mut page| {
            self.cancel().poll()?;
            let checked = ListPage(&page).check();
            if let Some(Value::Array(items)) = page.get_mut(VALUE) {
                on_items(items);
            }
            checked
        })
    }
}

pub(crate) struct PageTrail {
    followed: HashSet<blake3::Hash>,
    cap: usize,
}

impl PageTrail {
    pub(crate) fn new(first: &str, cap: usize) -> PageTrail {
        PageTrail {
            followed: HashSet::from([blake3::hash(first.as_bytes())]),
            cap,
        }
    }

    pub(crate) fn follow(&mut self, next: &str) -> Result<(), GraphError> {
        if self.followed.len() >= self.cap {
            return Err(GraphError::Malformed(format!(
                "list has more than {} pages",
                self.cap
            )));
        }
        if !self.followed.insert(blake3::hash(next.as_bytes())) {
            return Err(GraphError::Malformed(
                "list page repeats a nextLink already followed".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct ListPage<'v>(&'v Value);

impl ListPage<'_> {
    fn check(self) -> Result<(), GraphError> {
        let reason = if self.0.get(ERROR).is_some() {
            "list page carries an error"
        } else if !self.0.get(VALUE).is_some_and(Value::is_array) {
            "list page has no value array"
        } else if self.0.get(NEXT_LINK).is_some_and(|next| !next.is_string()) {
            "list page has an unusable nextLink"
        } else {
            return Ok(());
        };
        Err(GraphError::Malformed(reason.to_owned()))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/graph/api/tests.rs"]
mod tests;
