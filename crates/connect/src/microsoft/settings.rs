/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::Value;
use vandelay_engine::exchange::date::WireDate;
use vandelay_engine::exchange::graph::client::GraphClient;
use vandelay_engine::exchange::graph::error::GraphError;
use vandelay_engine::exchange::tz::ZoneId;
use vandelay_engine::jmap::wire::vacation_response::VacationResponse;
use vandelay_engine::rules::RawRules;
use vandelay_engine::rules::graph::GraphRule;

use super::{ERROR, collect_graph, forbidden, graph_error, parse};
use crate::error::ConnectError;
use crate::model::{Loss, LossKind};
use crate::reply::{AutoReply, ReplyAudience, ReplyStatus, ReplyWindow, setting};

const RULES: &str = "/mailFolders/inbox/messageRules";
const REPLIES: &str = "/mailboxSettings?$select=automaticRepliesSetting";
const UTC: &str = "Etc/UTC";
const RULES_UNREADABLE: &str = "the inbox rules could not be read (the app lacks MailboxSettings.Read, or Graph does not serve this mailbox); they are not migrated";
const REPLY_UNREADABLE: &str = "the automatic reply could not be read (the app lacks MailboxSettings.Read, or Graph does not serve this mailbox); it is not migrated";
const RULES_UNNAMED: &str = "an inbox rule could not be read and has neither an id nor a name; the inbox rules are not migrated";
const RULE_UNPARSED: &str = "could not be read and is not migrated";
const REPLY_MALFORMED: &str = "the automatic reply answer is not an object or carries an error";
const REPLY_STATUS: &str = "the automatic reply has an unknown status; it is not migrated";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MailboxReplies {
    #[serde(default)]
    automatic_replies_setting: Option<AutoReplies>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutoReplies {
    #[serde(default)]
    status: Option<Status>,
    #[serde(default)]
    external_audience: Option<Audience>,
    #[serde(default)]
    internal_reply_message: Option<String>,
    #[serde(default)]
    external_reply_message: Option<String>,
    #[serde(default)]
    scheduled_start_date_time: Option<ZonedTime>,
    #[serde(default)]
    scheduled_end_date_time: Option<ZonedTime>,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Status {
    Disabled,
    AlwaysEnabled,
    Scheduled,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Audience {
    None,
    ContactsOnly,
    All,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ZonedTime {
    date_time: Box<str>,
    #[serde(default)]
    time_zone: Option<Box<str>>,
}

impl ZonedTime {
    fn utc(&self) -> Option<String> {
        let zone = match self.time_zone.as_deref().map(str::trim) {
            None | Some("") => UTC.to_owned(),
            Some(zone) => ZoneId(zone).iana()?,
        };
        WireDate(&self.date_time).utc_in(&zone)
    }
}

impl AutoReplies {
    fn vacation(self, losses: &mut Vec<Loss>) -> Option<VacationResponse> {
        let status = match self.status.unwrap_or(Status::Disabled) {
            Status::Disabled => ReplyStatus::Disabled,
            Status::AlwaysEnabled => ReplyStatus::Enabled,
            Status::Scheduled => ReplyStatus::Scheduled,
            Status::Unknown => {
                losses.push(setting(REPLY_STATUS));
                return None;
            }
        };
        let window = match (
            status,
            &self.scheduled_start_date_time,
            &self.scheduled_end_date_time,
        ) {
            (ReplyStatus::Scheduled, Some(from), Some(to)) => from
                .utc()
                .zip(to.utc())
                .map(|(from, to)| ReplyWindow { from, to }),
            _ => None,
        };
        let reply = AutoReply {
            status,
            audience: match self.external_audience.unwrap_or(Audience::All) {
                Audience::None => ReplyAudience::Internal,
                Audience::ContactsOnly => ReplyAudience::Contacts,
                Audience::All => ReplyAudience::All,
                Audience::Unknown => ReplyAudience::Unknown,
            },
            internal: self.internal_reply_message,
            external: self.external_reply_message,
            window,
        };
        Some(reply.vacation(losses))
    }
}

pub(super) fn vacation(
    client: &GraphClient,
    user: &str,
    losses: &mut Vec<Loss>,
) -> Result<Option<VacationResponse>, ConnectError> {
    let value = match client.get_json(&format!("{user}{REPLIES}")) {
        Ok(value) => value,
        Err(error) if unreadable(&error) => {
            losses.push(setting(REPLY_UNREADABLE));
            return Ok(None);
        }
        Err(error) => return Err(graph_error(error)),
    };
    if !value.is_object() || value.get(ERROR).is_some() {
        return Err(graph_error(GraphError::Malformed(REPLY_MALFORMED.into())));
    }
    let replies: MailboxReplies = parse(value)?;
    Ok(Some(match replies.automatic_replies_setting {
        Some(replies) => match replies.vacation(losses) {
            Some(vacation) => vacation,
            None => return Ok(None),
        },
        None => VacationResponse::default(),
    }))
}

pub(super) fn rules(
    client: &GraphClient,
    user: &str,
    losses: &mut Vec<Loss>,
) -> Result<Option<RawRules>, ConnectError> {
    let values = match collect_graph::<Value>(client, &format!("{user}{RULES}")) {
        Ok(values) => values,
        Err(error) if unreadable(&error) => {
            losses.push(rule_loss(RULES_UNREADABLE.into()));
            return Ok(None);
        }
        Err(error) => return Err(graph_error(error)),
    };
    let mut rules = Vec::with_capacity(values.len());
    for value in values {
        match GraphRule::deserialize(&value) {
            Ok(rule) => rules.push(rule),
            Err(error) => match unparsed(&value, &error) {
                Some(detail) => losses.push(rule_loss(detail)),
                None => {
                    losses.push(rule_loss(RULES_UNNAMED.into()));
                    return Ok(None);
                }
            },
        }
    }
    Ok(Some(RawRules::Graph(rules)))
}

fn unparsed(value: &Value, error: &serde_json::Error) -> Option<Box<str>> {
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
    };
    let mut detail = String::with_capacity(128);
    match (text("displayName"), text("id")) {
        (Some(name), _) => {
            let _ = write!(detail, "mail rule \"{name}\": ");
        }
        (None, Some(id)) => {
            let _ = write!(detail, "inbox rule {id}: ");
        }
        (None, None) => return None,
    }
    let _ = write!(detail, "{RULE_UNPARSED} ({error})");
    Some(detail.into())
}

fn rule_loss(detail: Box<str>) -> Loss {
    Loss {
        kind: LossKind::Rule,
        detail,
    }
}

fn unreadable(error: &GraphError) -> bool {
    forbidden(error) || matches!(error, GraphError::Vanished)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/microsoft/settings/tests.rs"]
mod tests;
