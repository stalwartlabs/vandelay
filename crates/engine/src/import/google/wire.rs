/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::Deserialize;
use serde::de::IgnoredAny;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct Page<T> {
    #[serde(
        default = "Vec::new",
        alias = "connections",
        alias = "contactGroups",
        alias = "otherContacts"
    )]
    pub items: Vec<T>,
    pub next_page_token: Option<Box<str>>,
    pub error: Option<IgnoredAny>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEntry {
    pub id: Box<str>,
    #[serde(default)]
    pub summary: Box<str>,
    pub summary_override: Option<Box<str>>,
    pub description: Option<Box<str>>,
    pub time_zone: Option<Box<str>>,
    pub background_color: Option<Box<str>>,
    #[serde(default)]
    pub primary: bool,
    pub data_owner: Option<Box<str>>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub default_reminders: Vec<Reminder>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reminder {
    #[serde(default)]
    pub method: Box<str>,
    #[serde(default)]
    pub minutes: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub id: Box<str>,
    pub status: Option<Box<str>>,
    #[serde(rename = "iCalUID")]
    pub ical_uid: Option<Box<str>>,
    #[serde(default)]
    pub sequence: u32,
    pub summary: Option<Box<str>>,
    pub description: Option<Box<str>>,
    pub location: Option<Box<str>>,
    pub start: Option<When>,
    pub end: Option<When>,
    #[serde(default)]
    pub recurrence: Vec<Box<str>>,
    pub recurring_event_id: Option<Box<str>>,
    pub original_start_time: Option<When>,
    pub transparency: Option<Box<str>>,
    pub visibility: Option<Box<str>>,
    pub organizer: Option<Party>,
    #[serde(default)]
    pub attendees: Vec<Attendee>,
    pub reminders: Option<Reminders>,
    pub conference_data: Option<ConferenceData>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    pub created: Option<Box<str>>,
    pub updated: Option<Box<str>>,
    pub event_type: Option<Box<str>>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct When {
    pub date: Option<Box<str>>,
    pub date_time: Option<Box<str>>,
    pub time_zone: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Party {
    pub email: Option<Box<str>>,
    pub display_name: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attendee {
    pub email: Option<Box<str>>,
    pub display_name: Option<Box<str>>,
    pub response_status: Option<Box<str>>,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub resource: bool,
    #[serde(default)]
    pub organizer: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reminders {
    #[serde(default)]
    pub use_default: bool,
    #[serde(default)]
    pub overrides: Vec<Reminder>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConferenceData {
    #[serde(default)]
    pub entry_points: Vec<EntryPoint>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryPoint {
    pub entry_point_type: Option<Box<str>>,
    pub uri: Option<Box<str>>,
    pub label: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub file_url: Option<Box<str>>,
    pub title: Option<Box<str>>,
    pub mime_type: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactGroup {
    pub resource_name: Box<str>,
    pub group_type: Option<Box<str>>,
    pub name: Option<Box<str>>,
    pub formatted_name: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Person {
    pub resource_name: Box<str>,
    pub names: Vec<Name>,
    pub nicknames: Vec<Valued>,
    pub email_addresses: Vec<Typed>,
    pub phone_numbers: Vec<Typed>,
    pub addresses: Vec<Address>,
    pub organizations: Vec<Organization>,
    pub birthdays: Vec<Birthday>,
    pub events: Vec<DatedEvent>,
    pub urls: Vec<Typed>,
    pub im_clients: Vec<ImClient>,
    pub sip_addresses: Vec<Typed>,
    pub relations: Vec<Relation>,
    pub biographies: Vec<Valued>,
    pub user_defined: Vec<UserDefined>,
    pub memberships: Vec<Membership>,
    pub photos: Vec<Photo>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Name {
    pub display_name: Option<Box<str>>,
    pub family_name: Option<Box<str>>,
    pub given_name: Option<Box<str>>,
    pub middle_name: Option<Box<str>>,
    pub honorific_prefix: Option<Box<str>>,
    pub honorific_suffix: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Valued {
    pub value: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Typed {
    pub value: Option<Box<str>>,
    #[serde(rename = "type")]
    pub kind: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Address {
    #[serde(rename = "type")]
    pub kind: Option<Box<str>>,
    pub po_box: Option<Box<str>>,
    pub extended_address: Option<Box<str>>,
    pub street_address: Option<Box<str>>,
    pub city: Option<Box<str>>,
    pub region: Option<Box<str>>,
    pub postal_code: Option<Box<str>>,
    pub country: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Organization {
    pub name: Option<Box<str>>,
    pub department: Option<Box<str>>,
    pub title: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Birthday {
    pub date: Option<Date>,
    pub text: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct DatedEvent {
    pub date: Option<Date>,
    #[serde(rename = "type")]
    pub kind: Option<Box<str>>,
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(default)]
pub struct Date {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ImClient {
    pub username: Option<Box<str>>,
    pub protocol: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Relation {
    pub person: Option<Box<str>>,
    #[serde(rename = "type")]
    pub kind: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct UserDefined {
    pub key: Option<Box<str>>,
    pub value: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Membership {
    pub contact_group_membership: Option<GroupMembership>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GroupMembership {
    pub contact_group_resource_name: Option<Box<str>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Photo {
    pub url: Option<Box<str>>,
    pub default: bool,
}
