/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;

use serde::de::DeserializeOwned;
use url::{Origin, Url};

use crate::gmail::{GmailClient, GmailError};
use crate::net::encode::{Percent, SafeSet};

use super::wire::{CalendarEntry, ContactGroup, Event, Page, Person};

pub const CALENDAR_API: &str = "https://www.googleapis.com/calendar/v3";
pub const PEOPLE_API: &str = "https://people.googleapis.com/v1";

const MAX_PAGES: usize = 100_000;
const PHOTO_HOST: &str = ".googleusercontent.com";
const HTTPS: &str = "https";
const CALENDAR_LIST: &str = "/users/me/calendarList?maxResults=250&showHidden=true";
const EVENTS: &str = "/events?maxResults=2500&singleEvents=false&showDeleted=true";
const GROUPS: &str = "/contactGroups?pageSize=1000&groupFields=name,groupType";
const CONNECTIONS: &str = "/people/me/connections?pageSize=1000&sources=READ_SOURCE_TYPE_CONTACT\
    &personFields=names,nicknames,emailAddresses,phoneNumbers,addresses,organizations,birthdays,\
    events,urls,imClients,sipAddresses,relations,biographies,userDefined,memberships,photos";
const OTHER_CONTACTS: &str =
    "/otherContacts?pageSize=1000&readMask=names,emailAddresses,phoneNumbers,photos";

pub struct GoogleApi {
    client: GmailClient,
    calendar: Box<str>,
    people: Box<str>,
    quota_user: Box<str>,
    test_origin: Option<Origin>,
}

impl GoogleApi {
    pub fn new(client: GmailClient, calendar: &str, people: &str, user: &str) -> GoogleApi {
        let mut quota_user = String::with_capacity("&quotaUser=".len() + user.len());
        quota_user.push_str("&quotaUser=");
        Percent::encode_into(&mut quota_user, user, SafeSet::Unreserved);
        let test_origin = Url::parse(people)
            .ok()
            .filter(|base| base.scheme() != HTTPS)
            .map(|base| base.origin());
        GoogleApi {
            client,
            calendar: calendar.trim_end_matches('/').into(),
            people: people.trim_end_matches('/').into(),
            quota_user: quota_user.into_boxed_str(),
            test_origin,
        }
    }

    pub fn client(&self) -> &GmailClient {
        &self.client
    }

    pub fn calendars(&self) -> Result<Vec<CalendarEntry>, GmailError> {
        let mut out = Vec::new();
        let url = self.url(&self.calendar, &[CALENDAR_LIST, &self.quota_user]);
        self.pages(url, "calendar list", |entry| out.push(entry))?;
        Ok(out)
    }

    pub fn events(&self, calendar: &str) -> Result<Vec<Event>, GmailError> {
        let mut url = self.url(&self.calendar, &["/calendars/"]);
        Percent::encode_into(&mut url, calendar, SafeSet::Unreserved);
        url.push_str(EVENTS);
        url.push_str(&self.quota_user);
        let mut out = Vec::new();
        self.pages(url, "event list", |event| out.push(event))?;
        Ok(out)
    }

    pub fn groups(&self) -> Result<Vec<ContactGroup>, GmailError> {
        let mut out = Vec::new();
        self.pages(
            self.url(&self.people, &[GROUPS]),
            "contact group list",
            |group| out.push(group),
        )?;
        Ok(out)
    }

    pub fn connections(&self) -> Result<Vec<Person>, GmailError> {
        let mut out = Vec::new();
        self.pages(
            self.url(&self.people, &[CONNECTIONS]),
            "contact list",
            |person| out.push(person),
        )?;
        Ok(out)
    }

    pub fn other_contacts(&self) -> Result<Vec<Person>, GmailError> {
        let mut out = Vec::new();
        self.pages(
            self.url(&self.people, &[OTHER_CONTACTS]),
            "other contact list",
            |person| out.push(person),
        )?;
        Ok(out)
    }

    pub fn photo(&self, url: &str) -> Result<Vec<u8>, GmailError> {
        self.client.cancel().poll()?;
        if !self.photo_host(url) {
            return Err(GmailError::Malformed(
                "the photo is not on a Google photo host".to_owned(),
            ));
        }
        self.client.get(url)
    }

    fn photo_host(&self, url: &str) -> bool {
        let Ok(url) = Url::parse(url) else {
            return false;
        };
        let google = url.scheme() == HTTPS
            && url
                .host_str()
                .is_some_and(|host| host.ends_with(PHOTO_HOST));
        google || self.test_origin.as_ref() == Some(&url.origin())
    }

    fn url(&self, base: &str, parts: &[&str]) -> String {
        let mut url =
            String::with_capacity(base.len() + parts.iter().map(|p| p.len()).sum::<usize>() + 64);
        url.push_str(base);
        url.extend(parts.iter().copied());
        url
    }

    fn pages<T: DeserializeOwned>(
        &self,
        mut url: String,
        what: &str,
        mut each: impl FnMut(T),
    ) -> Result<(), GmailError> {
        let unpaged = url.len();
        let mut tokens: HashSet<Box<str>> = HashSet::new();
        loop {
            self.client.cancel().poll()?;
            let body = self.client.get(&url)?;
            let page: Page<T> = serde_json::from_slice(&body)
                .map_err(|err| GmailError::Malformed(format!("{what}: {err}")))?;
            if page.error.is_some() {
                return Err(GmailError::Malformed(format!("{what} carries an error")));
            }
            page.items.into_iter().for_each(&mut each);
            let Some(token) = page.next_page_token.filter(|t| !t.is_empty()) else {
                return Ok(());
            };
            url.truncate(unpaged);
            url.push_str("&pageToken=");
            Percent::encode_into(&mut url, &token, SafeSet::Unreserved);
            if tokens.len() >= MAX_PAGES || !tokens.insert(token) {
                return Err(GmailError::Malformed(format!("{what} does not end")));
            }
        }
    }
}
