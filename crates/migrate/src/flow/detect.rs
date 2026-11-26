/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, Transaction, params};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde::de::value::Error as NameError;
use time::OffsetDateTime;
use url::Url;
use vandelay_connect::SystemId;
use vandelay_connect::detect::{
    Confidence, DetectedField, Detection, FieldValue, Outcome, Probe, ProbeLine, Side,
};
use vandelay_engine::net::http::LoggedUrl;

use crate::project::ProjectError;
use crate::project::binding::Identities;
use crate::text::ExactText;

use super::fields::{FieldId, StepDraft};
use super::id::StepId;
use super::msg::{Arg, Msg};
use super::value::{Kind, Origin, Value};
use super::view::{Block, CheckRow, CheckStatus, Datum, Level, SummaryRow};

const SELECT: &str = "SELECT key, value, origin, confidence FROM detections ORDER BY id";
const UPSERT: &str = "INSERT INTO detections (key, value, origin, confidence, at) \
     VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (key) DO UPDATE SET \
     value = excluded.value, origin = excluded.origin, \
     confidence = excluded.confidence, at = excluded.at";
const FORGET: &str = "DELETE FROM detections WHERE key = ?1";
const ENDPOINTS: [FieldId; 3] = [
    FieldId::SourceImap,
    FieldId::SourceSieve,
    FieldId::TargetUrl,
];
const PRESELECT: Confidence = Confidence::Medium;
const HTTPS: &str = "https";
const SRV_TCP: &str = "._tcp.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub field: FieldId,
    pub value: Value,
    pub probe: Probe,
    pub confidence: Confidence,
}

impl Found {
    pub const fn origin(&self) -> Origin {
        Origin::Detected {
            probe: self.probe,
            confidence: self.confidence,
        }
    }

    pub fn of(detection: &Detection) -> Vec<Found> {
        let mut found = Vec::with_capacity(detection.fields.len() + 1);
        if let Some(guess) = &detection.guess
            && guess.system.has_connector()
            && guess.confidence >= PRESELECT
            && let Some(evidence) = guess.evidence.first()
        {
            found.push(Found {
                field: FieldId::SourceSystem,
                value: Value::Choice(guess.system.name().into()),
                probe: evidence.probe,
                confidence: guess.confidence,
            });
        }
        found.extend(detection.fields.iter().filter_map(|value| {
            let field = plan_field(value.field)?;
            let line = deciding_line(detection, value)?;
            if field == FieldId::TargetUrl && !answered_for_typed_host(detection, line, value) {
                return None;
            }
            Some(Found {
                field,
                value: Value::Text(value.value.clone()),
                probe: line.probe,
                confidence: value.confidence,
            })
        }));
        found
    }

    pub fn echoes(&self, field: FieldId, value: &Value) -> bool {
        self.field == field
            && ENDPOINTS.contains(&field)
            && self
                .url()
                .zip(value.to_parsed::<Url>().ok())
                .is_some_and(|(found, posted)| found == posted)
    }

    fn url(&self) -> Option<Url> {
        let kind = self.field.spec().kind;
        if !matches!(kind, Kind::Url(_)) {
            return None;
        }
        kind.accept(self.value.clone()).ok()?.to_parsed().ok()
    }

    pub fn record(
        tx: &Transaction<'_>,
        found: &[Found],
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        let mut upsert = tx.prepare_cached(UPSERT)?;
        for found in found {
            let (Ok(value), Some(origin)) =
                (serde_json::to_string(&found.value), probe_name(found.probe))
            else {
                continue;
            };
            upsert.execute(params![
                found.field.key(),
                value,
                origin,
                confidence_rank(found.confidence),
                at.unix_timestamp()
            ])?;
        }
        Ok(())
    }

    pub fn replace(
        tx: &Transaction<'_>,
        side: Side,
        found: &[Found],
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        let step = match side {
            Side::Source => StepId::SourceAccess,
            Side::Target => StepId::Target,
        };
        Found::forget(tx, FieldId::of_step(step).map(|spec| spec.id))?;
        Found::record(tx, found, at)
    }

    pub fn forget(
        tx: &Transaction<'_>,
        fields: impl IntoIterator<Item = FieldId>,
    ) -> Result<(), ProjectError> {
        let mut forget = tx.prepare_cached(FORGET)?;
        for field in fields {
            forget.execute([field.key()])?;
        }
        Ok(())
    }

    pub fn load(conn: &Connection) -> Result<Vec<Found>, ProjectError> {
        if Identities::bound(conn)? != Identities::default() {
            return Ok(Vec::new());
        }
        let mut select = conn.prepare_cached(SELECT)?;
        let rows = select.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (key, value, origin, confidence) = row?;
            let parsed = FieldId::from_key(key.as_bytes()).and_then(|field| {
                Some(Found {
                    field,
                    value: serde_json::from_str(&value).ok()?,
                    probe: Probe::deserialize(origin.as_str().into_deserializer())
                        .map_err(|_: NameError| ())
                        .ok()?,
                    confidence: usize::try_from(confidence)
                        .ok()
                        .and_then(|rank| Confidence::ALL.get(rank))
                        .copied()?,
                })
            });
            found.extend(parsed);
        }
        Ok(found)
    }
}

impl StepDraft {
    pub fn agrees_with(&self, detected: &[Found]) -> bool {
        match self {
            StepDraft::SourceAccess(source) => {
                agrees(FieldId::SourceImap, source.imap.as_ref(), detected)
                    && agrees(FieldId::SourceSieve, source.sieve.as_ref(), detected)
                    && source.url.as_ref().is_none_or(|url| {
                        detected
                            .iter()
                            .filter(|found| found.field.spec().step == StepId::SourceAccess)
                            .filter_map(Found::url)
                            .any(|found| same_host(&found, url))
                    })
            }
            StepDraft::Target(target) => agrees(FieldId::TargetUrl, target.url.as_ref(), detected),
            _ => true,
        }
    }

    pub fn takes_detected(&self, field: FieldId) -> bool {
        match self {
            StepDraft::SourceAccess(source) => source.takes_detected(field),
            _ => true,
        }
    }

    pub fn fill_detected(&mut self, found: &Found) -> bool {
        if found.field.spec().step != self.step()
            || self.is_set(found.field)
            || !self.takes_detected(found.field)
        {
            return false;
        }
        found
            .field
            .spec()
            .kind
            .accept(found.value.clone())
            .is_ok_and(|value| self.set(found.field, &value).is_ok())
    }
}

pub fn blocks(detection: &Detection, side: Side, blocks: &mut Vec<Block>) {
    let rows = detection.log.iter().map(CheckRow::from).collect();
    blocks.push(Block::Checks { rows });
    let mut summary = Vec::with_capacity(detection.fields.len() + 1);
    if side == Side::Source {
        summary.push(SummaryRow {
            label: Msg::DetectSystem,
            value: match &detection.guess {
                Some(guess) => Datum::Msg {
                    msg: Msg::DetectGuess,
                    args: Box::new([
                        match system_label(guess.system) {
                            Some(label) => Arg::Msg(label),
                            None => Arg::Text(guess.system.name().into()),
                        },
                        Arg::Msg(guess.confidence.into()),
                    ]),
                },
                None => Datum::Msg {
                    msg: Msg::DetectNoGuess,
                    args: Box::new([]),
                },
            },
        });
    } else if !detection
        .fields
        .iter()
        .any(|value| value.field == DetectedField::TargetJmapSessionUrl)
    {
        summary.push(SummaryRow {
            label: Msg::DetectTarget,
            value: Datum::Msg {
                msg: Msg::DetectTargetNotFound,
                args: Box::new([]),
            },
        });
    }
    summary.extend(detection.fields.iter().map(|value| SummaryRow {
        label: value.field.into(),
        value: Datum::Text(ExactText::boxed(&LoggedUrl(&value.value))),
    }));
    blocks.push(Block::Summary { rows: summary });
    if let Some(evidence) = &detection.migration_proxy {
        blocks.push(Block::Notice {
            level: Level::Info,
            msg: Msg::NoticeMigrationProxy,
            args: Box::new([Arg::Text(evidence.detail.clone())]),
        });
    }
}

impl From<&ProbeLine> for CheckRow {
    fn from(line: &ProbeLine) -> CheckRow {
        let (status, detail) = match &line.outcome {
            Outcome::Ok { detail } => (CheckStatus::Ok, detail),
            Outcome::Absent { detail } => (CheckStatus::Absent, detail),
            Outcome::Skipped { reason } => (CheckStatus::Warn, reason),
            Outcome::Failed { reason } => (CheckStatus::Error, reason),
        };
        CheckRow {
            status,
            msg: Msg::DetectProbe,
            args: Box::new([
                Arg::Text(probe_name(line.probe).unwrap_or_default().into_boxed_str()),
                Arg::Text(line.target.clone()),
                Arg::Text(detail.clone()),
                Arg::Count(u64::from(line.millis)),
            ]),
            why: None,
        }
    }
}

fn agrees(field: FieldId, set: Option<&Url>, detected: &[Found]) -> bool {
    set.is_none_or(|set| {
        detected
            .iter()
            .filter(|found| found.field == field)
            .filter_map(Found::url)
            .any(|found| found == *set)
    })
}

fn same_host(a: &Url, b: &Url) -> bool {
    a.host_str()
        .zip(b.host_str())
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
}

const fn plan_field(field: DetectedField) -> Option<FieldId> {
    match field {
        DetectedField::ImapUrl => Some(FieldId::SourceImap),
        DetectedField::SieveUrl => Some(FieldId::SourceSieve),
        DetectedField::TargetJmapSessionUrl => Some(FieldId::TargetUrl),
        DetectedField::CaldavUrl
        | DetectedField::CarddavUrl
        | DetectedField::JmapSessionUrl
        | DetectedField::MicrosoftTenant => None,
    }
}

impl From<DetectedField> for Msg {
    fn from(field: DetectedField) -> Msg {
        match field {
            DetectedField::ImapUrl => Msg::FieldSourceImap,
            DetectedField::SieveUrl => Msg::FieldSourceSieve,
            DetectedField::TargetJmapSessionUrl => Msg::FieldTargetUrl,
            DetectedField::CaldavUrl => Msg::DetectCaldav,
            DetectedField::CarddavUrl => Msg::DetectCarddav,
            DetectedField::JmapSessionUrl => Msg::DetectJmapSession,
            DetectedField::MicrosoftTenant => Msg::DetectMicrosoftTenant,
        }
    }
}

impl From<Confidence> for Msg {
    fn from(confidence: Confidence) -> Msg {
        match confidence {
            Confidence::Low => Msg::ConfidenceLow,
            Confidence::Medium => Msg::ConfidenceMedium,
            Confidence::High => Msg::ConfidenceHigh,
        }
    }
}

const fn system_label(system: SystemId) -> Option<Msg> {
    match system {
        SystemId::Dovecot => Some(Msg::SystemDovecot),
        SystemId::DockerMailserver => Some(Msg::SystemDockerMailserver),
        SystemId::IRedMail => Some(Msg::SystemIredmail),
        SystemId::Imap => Some(Msg::SystemImap),
        SystemId::Microsoft365 => Some(Msg::SystemMicrosoft365),
        SystemId::Google => Some(Msg::SystemGoogle),
        SystemId::Mailcow => Some(Msg::SystemMailcow),
        SystemId::Modoboa => Some(Msg::SystemModoboa),
        SystemId::Mailu => Some(Msg::SystemMailu),
        SystemId::MailInABox => Some(Msg::SystemMailInABox),
        SystemId::Zimbra => Some(Msg::SystemZimbra),
        SystemId::ExchangeOnPrem => Some(Msg::SystemExchange),
        _ => None,
    }
}

const fn confidence_rank(confidence: Confidence) -> i64 {
    match confidence {
        Confidence::Low => 0,
        Confidence::Medium => 1,
        Confidence::High => 2,
    }
}

fn deciding_line<'a>(detection: &'a Detection, value: &FieldValue) -> Option<&'a ProbeLine> {
    let index = *value.evidence.last()?;
    detection.log.iter().find(|line| line.index == index)
}

fn answered_for_typed_host(detection: &Detection, line: &ProbeLine, value: &FieldValue) -> bool {
    let (Ok(probed), Ok(answer)) = (Url::parse(&line.target), Url::parse(&value.value)) else {
        return false;
    };
    if probed.scheme() == HTTPS && answer.scheme() != HTTPS {
        return false;
    }
    let Some(answered) = answer.host_str() else {
        return false;
    };
    let srv_domain = value
        .evidence
        .iter()
        .filter_map(|index| detection.log.iter().find(|line| line.index == *index))
        .find(|line| line.probe == Probe::Srv)
        .map(|line| line.target.split_once(SRV_TCP).map(|(_, domain)| domain));
    let typed = match srv_domain {
        Some(domain) => domain,
        None => probed.host_str(),
    };
    typed.is_some_and(|typed| typed.eq_ignore_ascii_case(answered))
}

fn probe_name(probe: Probe) -> Option<String> {
    match serde_json::to_value(probe) {
        Ok(serde_json::Value::String(name)) => Some(name),
        _ => None,
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/detect/tests.rs"]
mod tests;
