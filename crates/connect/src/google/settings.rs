/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use memchr::memmem;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use vandelay_engine::error::Error;
use vandelay_engine::exchange::oauth::{OAuthError, OAuthFailure};
use vandelay_engine::imap::name::NameEncoding;
use vandelay_engine::import::Keyed;
use vandelay_engine::jmap::wire::common::EmailAddress;
use vandelay_engine::jmap::wire::identity::Identity;
use vandelay_engine::jmap::wire::vacation_response::VacationResponse;
use vandelay_engine::rules::gmail::GmailFilter;
use vandelay_engine::rules::{self, ForwardCopy, MailRuleRow, RawRules, RuleCaps};
use vandelay_engine::sync::dates::Rfc3339;

use super::{Answer, GMAIL_PROTO, SETTINGS_SCOPES, Source, rest, token_error};
use crate::error::ConnectError;
use crate::model::{Cx, Loss, LossKind, Principal, Settings, SettingsRows};
use crate::rest::{RestClient, RestError};

const FORWARDING_ORIGIN: &str = "autoForwarding";
const FORWARDING_NAME: &str = "Gmail forwarding";
const MILLIS: u64 = 1000;
const MAX_RFC3339_SECS: u64 = 253_402_300_799;
const NO_CONTENT: u16 = 204;
const RATE_LIMITS: [&str; 2] = ["LimitExceeded", "Limit Exceeded"];
const SCOPE_REFUSED: &str = "the service account is not delegated gmail.readonly for this user; filters, forwarding, the vacation reply and send-as addresses are not migrated";
const FILTERS_UNREADABLE: &str = "the Gmail filters are not readable (http 403 or 404); they are not migrated; check that the Gmail API is enabled in the service account's project and that gmail.readonly is delegated";
const LABELS_UNREADABLE: &str = "the Gmail labels are not readable (http 403 or 404, or an empty answer); the filters are not migrated; check that the Gmail API is enabled in the service account's project and that gmail.readonly is delegated";
const VACATION_UNREADABLE: &str = "the Gmail vacation reply is not readable (http 403 or 404); it is not migrated; check that the Gmail API is enabled in the service account's project and that gmail.readonly is delegated";
const FORWARDING_UNREADABLE: &str = "the Gmail forwarding setting is not readable (http 403 or 404); it is not migrated; check that the Gmail API is enabled in the service account's project and that gmail.readonly is delegated";
const SEND_AS_UNREADABLE: &str = "the Gmail send-as addresses are not readable (http 403 or 404, or an empty answer); they are not migrated; check that the Gmail API is enabled in the service account's project and that gmail.readonly is delegated";
const DELEGATES_UNREADABLE: &str = "the Gmail delegates are not readable; check that the Gmail API is enabled in the service account's project and that mail delegation is on in the Admin console";
const AUDIENCE_CONTACTS: &str = "senders in the user's contacts";
const AUDIENCE_DOMAIN: &str = "senders in the organisation";
const AUDIENCE_BOTH: &str = "senders in the user's contacts within the organisation";
const FILTER_WITHOUT_ID: &str =
    "a Gmail filter without an id could not be read; the filters are not migrated";
const LABEL_WITHOUT_ID: &str =
    "a Gmail label without an id or name could not be read; the filters are not migrated";
const VACATION_SCHEDULE: &str =
    "the vacation reply schedule could not be read; the reply is migrated turned off";

#[derive(Deserialize, Default)]
struct LabelList {
    #[serde(default)]
    labels: Vec<Value>,
}

#[derive(Deserialize)]
struct Label {
    id: Box<str>,
    name: Box<str>,
    #[serde(default, rename = "type")]
    kind: LabelType,
}

#[derive(Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum LabelType {
    System,
    User,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Default)]
struct FilterList {
    #[serde(default)]
    filter: Vec<Value>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Vacation {
    enable_auto_reply: bool,
    response_subject: Option<String>,
    response_body_plain_text: Option<String>,
    response_body_html: Option<String>,
    restrict_to_contacts: bool,
    restrict_to_domain: bool,
    start_time: Option<Box<str>>,
    end_time: Option<Box<str>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct AutoForwarding {
    enabled: bool,
    email_address: Option<Box<str>>,
    disposition: Disposition,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Disposition {
    LeaveInInbox,
    Archive,
    Trash,
    MarkRead,
    #[default]
    #[serde(other)]
    Unspecified,
}

#[derive(Deserialize, Default)]
struct SendAsList {
    #[serde(default, rename = "sendAs")]
    send_as: Vec<SendAs>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendAs {
    send_as_email: Box<str>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    reply_to_address: Option<String>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    verification_status: Verification,
}

#[derive(Deserialize, Default)]
struct DelegateList {
    #[serde(default)]
    delegates: Vec<Delegate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Delegate {
    delegate_email: Box<str>,
    #[serde(default)]
    verification_status: Verification,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Verification {
    Accepted,
    Pending,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unreadable {
    Denied,
    AnyStatus,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NoContent {
    EmptyList,
    Malformed,
}

struct Mailbox<'a> {
    client: RestClient,
    user: &'a str,
}

impl Source {
    pub fn settings(&self, account: &Principal, cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        if !account.has_gmail() {
            return Ok(Settings::default());
        }
        let key = self.key(cx)?;
        let user = account.address.as_str();
        cx.cancel.check()?;
        let token = self.grant(&key, user, SETTINGS_SCOPES, cx)?;
        let mut losses = Vec::new();
        let mut rows = SettingsRows {
            url: self.endpoints.gmail.clone(),
            identities: None,
            vacation: None,
            rules: None,
            forwarding: None,
            sieve: Some(Vec::new()),
        };
        match token.prepare() {
            Ok(()) => {}
            Err(OAuthError(_, OAuthFailure::Refused)) => {
                losses.push(loss(LossKind::Setting, SCOPE_REFUSED));
                return Ok(Settings {
                    rows: Some(rows),
                    losses,
                });
            }
            Err(error) => return Err(token_error(error)),
        }
        let mailbox = Mailbox {
            client: rest(
                &self.endpoints.gmail,
                GMAIL_PROTO,
                token,
                &Source::options(cx),
            )?,
            user,
        };
        rows.identities = mailbox.identities(&mut losses)?;
        rows.vacation = mailbox.vacation(&mut losses)?;
        rows.forwarding = mailbox.forwarding(&mut losses)?;
        rows.rules = mailbox.rules(&mut losses)?;
        mailbox.delegates(&mut losses)?;
        Ok(Settings {
            rows: Some(rows),
            losses,
        })
    }
}

impl Mailbox<'_> {
    fn read<T: DeserializeOwned + Default>(
        &self,
        path: &[&str],
        unreadable: (LossKind, &str),
        tolerated: Unreadable,
        no_content: NoContent,
        losses: &mut Vec<Loss>,
    ) -> Result<Option<T>, ConnectError> {
        let call = path.iter().fold(
            self.client.get("users").segment(self.user),
            |call, segment| call.segment(segment),
        );
        let answer = call.send().and_then(|response| {
            if response.status() == NO_CONTENT && no_content == NoContent::EmptyList {
                return Ok(Answer(T::default()));
            }
            response.json()
        });
        match answer {
            Ok(Answer(value)) => Ok(Some(value)),
            Err(error @ RestError::Forbidden { .. }) if throttled(&error) => {
                Err(ConnectError::Engine(Error::Connection(error.to_string())))
            }
            Err(RestError::Forbidden { .. } | RestError::NotFound { .. }) => {
                losses.push(loss(unreadable.0, unreadable.1));
                Ok(None)
            }
            Err(RestError::Status { .. } | RestError::Malformed { .. })
                if tolerated == Unreadable::AnyStatus =>
            {
                losses.push(loss(unreadable.0, unreadable.1));
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn identities(
        &self,
        losses: &mut Vec<Loss>,
    ) -> Result<Option<Vec<Keyed<Identity>>>, ConnectError> {
        let Some(list) = self.read::<SendAsList>(
            &["settings", "sendAs"],
            (LossKind::Setting, SEND_AS_UNREADABLE),
            Unreadable::Denied,
            NoContent::Malformed,
            losses,
        )?
        else {
            return Ok(None);
        };
        if list.send_as.is_empty() {
            losses.push(loss(LossKind::Setting, SEND_AS_UNREADABLE));
            return Ok(None);
        }
        let mut identities = Vec::with_capacity(list.send_as.len());
        for send_as in list.send_as {
            if send_as.verification_status == Verification::Pending {
                losses.push(Loss::setting(format_args!(
                    "send-as address {} is not verified in Gmail; it is not migrated",
                    send_as.send_as_email
                )));
                continue;
            }
            identities.push(Keyed {
                origin: send_as.send_as_email.to_ascii_lowercase().into_boxed_str(),
                row: Identity {
                    id: None,
                    name: send_as.display_name.unwrap_or_default(),
                    email: send_as.send_as_email.into_string(),
                    reply_to: send_as
                        .reply_to_address
                        .filter(|address| !address.trim().is_empty())
                        .map(|email| vec![EmailAddress { name: None, email }]),
                    bcc: None,
                    text_signature: String::new(),
                    html_signature: send_as.signature.unwrap_or_default(),
                },
            });
        }
        Ok(Some(identities))
    }

    fn vacation(&self, losses: &mut Vec<Loss>) -> Result<Option<VacationResponse>, ConnectError> {
        let Some(settings) = self.read::<Vacation>(
            &["settings", "vacation"],
            (LossKind::Setting, VACATION_UNREADABLE),
            Unreadable::Denied,
            NoContent::Malformed,
            losses,
        )?
        else {
            return Ok(None);
        };
        let mut vacation = VacationResponse {
            is_enabled: settings.enable_auto_reply,
            subject: non_empty(settings.response_subject),
            text_body: non_empty(settings.response_body_plain_text),
            html_body: non_empty(settings.response_body_html),
            ..VacationResponse::default()
        };
        match (
            instant(settings.start_time.as_deref()),
            instant(settings.end_time.as_deref()),
        ) {
            (Some(from), Some(to)) => {
                vacation.from_date = from;
                vacation.to_date = to;
            }
            _ if vacation.is_enabled => {
                losses.push(loss(LossKind::Setting, VACATION_SCHEDULE));
                vacation.is_enabled = false;
            }
            _ => {}
        }
        let audience = match (settings.restrict_to_contacts, settings.restrict_to_domain) {
            (false, false) => None,
            (true, false) => Some(AUDIENCE_CONTACTS),
            (false, true) => Some(AUDIENCE_DOMAIN),
            (true, true) => Some(AUDIENCE_BOTH),
        };
        if let Some(audience) = audience.filter(|_| vacation.is_enabled) {
            losses.push(Loss::setting(format_args!(
                "the automatic reply was limited to {audience} on the source; Stalwart cannot limit it, so it was migrated turned off; turn it on to reply to every sender"
            )));
            vacation.is_enabled = false;
        }
        Ok(Some(vacation))
    }

    fn forwarding(
        &self,
        losses: &mut Vec<Loss>,
    ) -> Result<Option<Vec<Keyed<MailRuleRow>>>, ConnectError> {
        let Some(forwarding) = self.read::<AutoForwarding>(
            &["settings", "autoForwarding"],
            (LossKind::Setting, FORWARDING_UNREADABLE),
            Unreadable::Denied,
            NoContent::Malformed,
            losses,
        )?
        else {
            return Ok(None);
        };
        let address = match forwarding.email_address.as_deref().map(str::trim) {
            Some(address) if forwarding.enabled && !address.is_empty() => address,
            _ => return Ok(Some(Vec::new())),
        };
        let copy = match forwarding.disposition {
            Disposition::LeaveInInbox | Disposition::Unspecified => ForwardCopy::Keep,
            Disposition::MarkRead => ForwardCopy::KeepRead,
            Disposition::Trash => ForwardCopy::Trash,
            Disposition::Archive => {
                losses.push(Loss::setting(format_args!(
                    "mail forwarding to {address}: Gmail archived its copy; Stalwart keeps it in the inbox"
                )));
                ForwardCopy::Keep
            }
        };
        let converted = rules::forwarding(
            FORWARDING_ORIGIN,
            FORWARDING_NAME,
            &[address],
            copy,
            RuleCaps::UNCAPPED,
        );
        losses.extend(converted.losses.iter().map(|lost| {
            Loss::setting(format_args!(
                "mail forwarding to {address}: {}, {}",
                lost.effect, lost.reason
            ))
        }));
        Ok(Some(converted.rules))
    }

    fn rules(&self, losses: &mut Vec<Loss>) -> Result<Option<RawRules>, ConnectError> {
        let Some(filters) = self.read::<FilterList>(
            &["settings", "filters"],
            (LossKind::Rule, FILTERS_UNREADABLE),
            Unreadable::Denied,
            NoContent::EmptyList,
            losses,
        )?
        else {
            return Ok(None);
        };
        let Some(labels) = self.read::<LabelList>(
            &["labels"],
            (LossKind::Rule, LABELS_UNREADABLE),
            Unreadable::Denied,
            NoContent::Malformed,
            losses,
        )?
        else {
            return Ok(None);
        };
        if labels.labels.is_empty() {
            losses.push(loss(LossKind::Rule, LABELS_UNREADABLE));
            return Ok(None);
        }
        let Some(filters) = items::<GmailFilter>(
            filters.filter,
            &["id"],
            ("Gmail filter", FILTER_WITHOUT_ID),
            losses,
        ) else {
            return Ok(None);
        };
        let Some(labels) = items::<Label>(
            labels.labels,
            &["id", "name"],
            ("Gmail label", LABEL_WITHOUT_ID),
            losses,
        ) else {
            return Ok(None);
        };
        let labels = labels
            .into_iter()
            .filter(|label| label.kind == LabelType::User)
            .filter_map(|label| {
                NameEncoding::Utf8
                    .mailbox(&label.name)
                    .ok()
                    .map(|folder| (label.id, folder.into_boxed_str()))
            })
            .collect();
        Ok(Some(RawRules::Gmail { filters, labels }))
    }

    fn delegates(&self, losses: &mut Vec<Loss>) -> Result<(), ConnectError> {
        let Some(list) = self.read::<DelegateList>(
            &["settings", "delegates"],
            (LossKind::Setting, DELEGATES_UNREADABLE),
            Unreadable::AnyStatus,
            NoContent::EmptyList,
            losses,
        )?
        else {
            return Ok(());
        };
        losses.extend(
            list.delegates
                .iter()
                .filter(|delegate| delegate.verification_status == Verification::Accepted)
                .map(|delegate| {
                    Loss::setting(format_args!(
                        "mail delegate {} (Gmail delegation) is not migrated; grant the access on Stalwart",
                        delegate.delegate_email
                    ))
                }),
        );
        Ok(())
    }
}

fn items<T: DeserializeOwned>(
    values: Vec<Value>,
    keys: &[&str],
    (what, keyless): (&str, &str),
    losses: &mut Vec<Loss>,
) -> Option<Vec<T>> {
    let mut parsed = Vec::with_capacity(values.len());
    let mut failed = Vec::new();
    for value in values {
        let Some(key) = keys
            .iter()
            .find_map(|key| value.get(key).and_then(Value::as_str))
            .filter(|key| !key.trim().is_empty())
            .map(Box::<str>::from)
        else {
            losses.push(loss(LossKind::Rule, keyless));
            return None;
        };
        match serde_json::from_value(value) {
            Ok(item) => parsed.push(item),
            Err(_) => failed.push(key),
        }
    }
    losses.extend(failed.iter().map(|key| {
        Loss::rule(format_args!(
            "{what} {key} could not be read; it is not migrated"
        ))
    }));
    Some(parsed)
}

fn instant(millis: Option<&str>) -> Option<Option<String>> {
    match millis.map(str::trim) {
        None | Some("") => Some(None),
        Some(millis) => millis
            .parse::<u64>()
            .ok()
            .map(|millis| millis / MILLIS)
            .filter(|secs| *secs <= MAX_RFC3339_SECS)
            .map(|secs| Some(Rfc3339::from_unix(secs))),
    }
}

fn throttled(error: &RestError) -> bool {
    let RestError::Forbidden { body, .. } = error else {
        return false;
    };
    RATE_LIMITS
        .iter()
        .any(|limit| memmem::find(body.as_bytes(), limit.as_bytes()).is_some())
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}

fn loss(kind: LossKind, text: &str) -> Loss {
    Loss::new(kind, format_args!("{text}"))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/google/settings/tests.rs"]
mod tests;
