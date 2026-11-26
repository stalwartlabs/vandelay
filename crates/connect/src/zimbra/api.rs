/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;
use std::slice;

use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use super::soap::By;

pub const MAILBOX_SERVICE: &str = "mailbox";
pub const DIRECTORY_TYPES: &str = "accounts,resources,distributionlists,dynamicgroups";
pub const SORT_BY_NAME: &str = "name";
pub const BY_ID: &str = "id";
pub const BY_NAME: &str = "name";
pub const ALL_RESULTS: u32 = 0;
pub const TRUE: &str = "TRUE";
pub const FALSE: &str = "FALSE";

macro_rules! attributes {
    (@ty one) => { Option<Box<str>> };
    (@ty many) => { Vec<Box<str>> };
    (@set one, $slot:expr, $value:ident) => { $slot = Some($value.into()) };
    (@set many, $slot:expr, $value:ident) => { $slot.push($value.into()) };
    ($($group:ident { $($name:literal => $field:ident: $kind:ident,)+ })+) => {
        #[derive(Debug, Clone, Default, PartialEq, Eq)]
        pub struct Attrs {
            $($(pub $field: attributes!(@ty $kind),)+)+
        }

        $(pub const $group: &[&str] = &[$($name,)+];)+

        impl Attrs {
            fn set(&mut self, name: &str, value: Cow<'_, str>) {
                hashify::fnc_map!(name.as_bytes(),
                    $($($name => { attributes!(@set $kind, self.$field, value) },)+)+
                    _ => {}
                )
            }
        }
    };
}

attributes! {
    DIRECTORY_ATTRS {
        "displayName" => display: one,
        "zimbraAccountStatus" => status: one,
        "zimbraMailStatus" => mail_status: one,
        "zimbraMailAlias" => aliases: many,
        "zimbraMailQuota" => quota: one,
        "zimbraMailHost" => mail_host: one,
        "zimbraMailCatchAllAddress" => catch_all: many,
        "zimbraIsSystemAccount" => system_account: one,
        "zimbraIsSystemResource" => system_resource: one,
        "zimbraIsExternalVirtualAccount" => external: one,
        "zimbraCalResType" => resource_type: one,
        "zimbraCalResCapacity" => capacity: one,
        "zimbraCalResAutoAcceptDecline" => auto_accept: one,
        "zimbraCalResAutoDeclineIfBusy" => decline_busy: one,
        "zimbraCalResAutoDeclineRecurring" => decline_recurring: one,
        "zimbraImapEnabled" => imap_enabled: one,
        "zimbraPrefImapEnabled" => pref_imap_enabled: one,
    }
    DOMAIN_ATTRS {
        "zimbraDomainType" => domain_type: one,
        "zimbraDomainAliasTargetId" => alias_target: one,
        "zimbraMailCatchAllForwardingAddress" => catch_all_forward: one,
    }
    SETTINGS_ATTRS {
        "zimbraPrefMailForwardingAddress" => forward: one,
        "zimbraPrefMailLocalDeliveryDisabled" => local_delivery_disabled: one,
        "zimbraMailForwardingAddress" => admin_forward: many,
        "zimbraPrefOutOfOfficeReplyEnabled" => out_of_office: one,
        "zimbraPrefOutOfOfficeReply" => out_of_office_reply: one,
        "zimbraPrefOutOfOfficeFromDate" => out_of_office_from: one,
        "zimbraPrefOutOfOfficeUntilDate" => out_of_office_until: one,
        "zimbraPrefOutOfOfficeExternalReplyEnabled" => external_reply_enabled: one,
        "zimbraPrefOutOfOfficeSuppressExternalReply" => suppress_external: one,
        "zimbraPrefOutOfOfficeCacheDuration" => reply_interval: one,
        "zimbraMailSieveScript" => sieve: one,
        "zimbraFeatureMailForwardingInFiltersEnabled" => filter_forwarding: one,
        "zimbraMailOutgoingSieveScript" => outgoing_sieve: one,
        "zimbraAdminSieveScriptBefore" => admin_sieve_before: one,
        "zimbraAdminSieveScriptAfter" => admin_sieve_after: one,
        "zimbraAdminOutgoingSieveScriptBefore" => admin_outgoing_before: one,
        "zimbraAdminOutgoingSieveScriptAfter" => admin_outgoing_after: one,
    }
}

impl Attrs {
    pub fn is(value: Option<&str>) -> bool {
        value == Some(TRUE)
    }
}

#[derive(Deserialize)]
struct Attr<'a> {
    #[serde(rename = "n", borrow)]
    name: Cow<'a, str>,
    #[serde(rename = "_content", borrow, default)]
    value: Option<Cow<'a, str>>,
}

impl<'de> Deserialize<'de> for Attrs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Attrs, D::Error> {
        struct AttrList;

        impl<'de> Visitor<'de> for AttrList {
            type Value = Attrs;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of Zimbra attributes")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Attrs, A::Error> {
                let mut attrs = Attrs::default();
                while let Some(attr) = seq.next_element::<Attr<'de>>()? {
                    if let Some(value) = attr.value {
                        attrs.set(&attr.name, value);
                    }
                }
                Ok(attrs)
            }
        }

        deserializer.deserialize_seq(AttrList)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Entry {
    pub name: Box<str>,
    #[serde(default)]
    pub id: Box<str>,
    #[serde(default, rename = "a")]
    pub attrs: Attrs,
}

#[derive(Debug, Default, Deserialize)]
pub struct Domains {
    #[serde(default, rename = "domain")]
    pub domains: Vec<Entry>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Servers {
    #[serde(default, rename = "server")]
    pub servers: Vec<Entry>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Found {
    #[serde(default, rename = "account")]
    pub accounts: Vec<Entry>,
    #[serde(default, rename = "calresource")]
    pub resources: Vec<Entry>,
    #[serde(default, rename = "dl")]
    pub lists: Vec<Entry>,
    #[serde(default)]
    pub more: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListAnswer {
    #[serde(default, rename = "dl")]
    pub lists: Vec<ListEntry>,
    #[serde(default)]
    pub more: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListEntry {
    #[serde(default)]
    pub dynamic: bool,
    #[serde(default, rename = "dlm")]
    pub members: Vec<Member>,
}

#[derive(Debug, Deserialize)]
pub struct Member {
    #[serde(rename = "_content")]
    pub address: Box<str>,
}

#[derive(Debug, Default, Deserialize)]
pub struct MailboxAnswer {
    #[serde(default, rename = "mbox")]
    pub mailboxes: Vec<MailboxRow>,
    #[serde(default)]
    pub more: bool,
}

#[derive(Debug, Deserialize)]
pub struct MailboxRow {
    #[serde(rename = "accountId")]
    pub account: Box<str>,
    #[serde(default, rename = "sizeCheckPoint")]
    pub size: u64,
}

#[derive(Debug, Default, Deserialize)]
pub struct AccountAnswer {
    #[serde(default, rename = "account")]
    pub accounts: Vec<Entry>,
}

#[derive(Debug, Default, Deserialize)]
pub struct FolderAnswer {
    #[serde(default, rename = "folder")]
    pub folders: Vec<Folder>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Folder {
    #[serde(default, rename = "folder")]
    pub folders: Vec<Folder>,
    #[serde(default, rename = "link")]
    pub links: Vec<Link>,
}

#[derive(Debug, Deserialize)]
pub struct Link {
    #[serde(rename = "absFolderPath")]
    pub path: Box<str>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TagAnswer {
    #[serde(default, rename = "tag")]
    pub tags: Vec<TagEntry>,
}

#[derive(Debug, Deserialize)]
pub struct TagEntry {
    pub id: Box<str>,
    pub name: Box<str>,
}

pub struct Links<'a> {
    pending: Vec<&'a Folder>,
    current: slice::Iter<'a, Link>,
}

impl FolderAnswer {
    pub fn links(&self) -> Links<'_> {
        Links {
            pending: self.folders.iter().collect(),
            current: [].iter(),
        }
    }
}

impl<'a> Iterator for Links<'a> {
    type Item = &'a Link;

    fn next(&mut self) -> Option<&'a Link> {
        loop {
            if let Some(link) = self.current.next() {
                return Some(link);
            }
            let folder = self.pending.pop()?;
            self.pending.extend(&folder.folders);
            self.current = folder.links.iter();
        }
    }
}

#[derive(Serialize)]
pub struct NoArguments {}

#[derive(Serialize)]
pub struct ServerQuery {
    pub service: &'static str,
}

#[derive(Serialize)]
pub struct DirectoryQuery<'a> {
    pub query: &'static str,
    pub types: &'static str,
    pub attrs: &'a str,
    #[serde(rename = "maxResults")]
    pub max_results: u32,
    pub limit: u32,
    pub offset: usize,
    #[serde(rename = "sortBy")]
    pub sort_by: &'static str,
}

#[derive(Serialize)]
pub struct ListQuery<'a> {
    pub dl: By<'a>,
    pub limit: u32,
}

#[derive(Serialize)]
pub struct AccountQuery<'a> {
    pub account: By<'a>,
    pub attrs: &'a str,
}

#[derive(Serialize)]
pub struct DelegateQuery<'a> {
    pub account: By<'a>,
    pub duration: u64,
}

#[derive(Deserialize)]
pub struct Delegated {
    #[serde(default, rename = "authToken")]
    pub tokens: Vec<DelegatedToken>,
    #[serde(default)]
    pub lifetime: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
pub struct DelegatedToken {
    #[serde(rename = "_content")]
    pub value: String,
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/zimbra/api/tests.rs"]
mod tests;
