/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fmt::{self, Write as _};
use std::mem;
use std::ops::Range;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use vandelay_engine::jmap::http::JmapClient;
use vandelay_engine::jmap::request::{ByteCount, MethodCall, Request, zeroize_value};
use vandelay_engine::jmap::session::{Limits, Session, SessionUrl};
use vandelay_engine::logging::BodyTrace;
use vandelay_engine::net::auth::Auth;
use vandelay_engine::net::http::ClientOptions;
use zeroize::Zeroize;

use crate::error::{SetError, StalwartError};
use crate::wire::action::Action;
use crate::wire::{JmapId, XObject};

const MAX_OBJECTS_PER_SET: u64 = 500;
const REQUEST_OVERHEAD: usize = 128;
const CALL_OVERHEAD: usize = 64;
const OP_OVERHEAD: usize = 8;
const ACTION_KEY: &str = "a";
const ACTION_CREATED: &str = "/created/a";
const ACTION_NOT_CREATED: &str = "/notCreated/a";

pub struct XClient {
    jmap: JmapClient,
    session: Session,
    limits: Limits,
}

#[derive(Clone)]
pub enum SetOp<'a, T> {
    Create { key: &'a str, object: &'a T },
    Update { id: &'a JmapId, patch: Value },
    Destroy { id: &'a JmapId },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Created(JmapId),
    Updated,
    Destroyed,
    Rejected(SetError),
    TooLarge,
    NotSent,
    Unknown,
}

#[derive(Debug)]
pub struct SetReport {
    pub outcomes: Vec<Outcome>,
    pub method_errors: Vec<SetError>,
    pub error: Option<StalwartError>,
}

struct EncodedOp<'a> {
    index: usize,
    section: Section,
    key: &'a str,
    value: Value,
    size: usize,
}

impl<'a> EncodedOp<'a> {
    fn new<T: XObject>(index: usize, op: SetOp<'a, T>) -> Result<EncodedOp<'a>, StalwartError> {
        let (section, key, mut value) = match op {
            SetOp::Create { key, object } => (Section::Create, key, serde_json::to_value(object)?),
            SetOp::Update { id, patch } => (Section::Update, id.0.as_str(), patch),
            SetOp::Destroy { id } => (Section::Destroy, id.0.as_str(), Value::Null),
        };
        let size = encoded_len(key).and_then(|k| Ok(k + OP_OVERHEAD + encoded_len(&value)?));
        match size {
            Ok(size) => Ok(EncodedOp {
                index,
                section,
                key,
                value,
                size,
            }),
            Err(error) => {
                zeroize_value(&mut value);
                Err(error)
            }
        }
    }

    fn encode_all<T: XObject>(ops: Vec<SetOp<'a, T>>) -> Result<Vec<EncodedOp<'a>>, StalwartError> {
        let mut out = Vec::with_capacity(ops.len());
        for (index, op) in ops.into_iter().enumerate() {
            match EncodedOp::new(index, op) {
                Ok(op) => out.push(op),
                Err(error) => {
                    out.iter_mut().for_each(|op| zeroize_value(&mut op.value));
                    return Err(error);
                }
            }
        }
        Ok(out)
    }

    fn call_args(ops: &mut [EncodedOp<'_>]) -> Value {
        let mut create = Map::new();
        let mut update = Map::new();
        let mut destroy = Vec::new();
        for op in ops {
            let value = mem::take(&mut op.value);
            match op.section {
                Section::Create => {
                    create.insert(op.key.to_owned(), value);
                }
                Section::Update => {
                    update.insert(op.key.to_owned(), value);
                }
                Section::Destroy => destroy.push(Value::String(op.key.to_owned())),
            }
        }
        let mut args = Map::with_capacity(3);
        if !create.is_empty() {
            args.insert("create".into(), Value::Object(create));
        }
        if !update.is_empty() {
            args.insert("update".into(), Value::Object(update));
        }
        if !destroy.is_empty() {
            args.insert("destroy".into(), Value::Array(destroy));
        }
        Value::Object(args)
    }
}

#[derive(Debug, Clone, Copy)]
struct Budget {
    max_size: usize,
    max_calls: usize,
    per_call: usize,
    call_overhead: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Section {
    Create,
    Update,
    Destroy,
}

impl<T: fmt::Debug> fmt::Debug for SetOp<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SetOp::Create { key, object } => f
                .debug_struct("Create")
                .field("key", key)
                .field("object", object)
                .finish(),
            SetOp::Update { id, .. } => f
                .debug_struct("Update")
                .field("id", id)
                .finish_non_exhaustive(),
            SetOp::Destroy { id } => f.debug_struct("Destroy").field("id", id).finish(),
        }
    }
}

impl SetReport {
    pub fn into_single(self, key: &str) -> Result<Outcome, StalwartError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        match self.outcomes.into_iter().next() {
            Some(Outcome::Rejected(error)) => Err(StalwartError::Rejected {
                key: key.into(),
                error,
            }),
            Some(outcome @ (Outcome::Created(_) | Outcome::Updated | Outcome::Destroyed)) => {
                Ok(outcome)
            }
            Some(outcome) => Err(StalwartError::unconfirmed(key, outcome)),
            None => Err(StalwartError::malformed("x:*/set returned no outcome")),
        }
    }
}

impl XClient {
    pub fn connect(
        url: &str,
        auth: Auth,
        options: ClientOptions,
    ) -> Result<XClient, StalwartError> {
        let jmap = JmapClient::new(auth, options);
        let session = Session::discover(&jmap, url)?;
        if !session.is_stalwart() {
            return Err(StalwartError::NotStalwart);
        }
        let limits = session.core_limits()?;
        jmap.set_limits(&limits);
        Ok(XClient {
            jmap,
            session,
            limits,
        })
    }

    pub fn jmap(&self) -> &JmapClient {
        &self.jmap
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub(crate) fn api_url(&self, path: &str) -> String {
        SessionUrl(&self.session.api_url).resolve(path)
    }

    fn send(&self, request: &Request, trace: BodyTrace) -> Result<Vec<MethodCall>, StalwartError> {
        Ok(request
            .send_as(&self.jmap, &self.session.api_url, trace)?
            .method_responses)
    }

    fn single(&self, method: &str, args: Value) -> Result<MethodCall, StalwartError> {
        let mut request = Request::new();
        request.call(method, args, "0");
        let response = self
            .send(&request, BodyTrace::Show)?
            .into_iter()
            .next()
            .ok_or_else(|| StalwartError::malformed("empty methodResponses"))?;
        response.check_error()?;
        Ok(response)
    }

    pub fn query<T: XObject>(&self, filter: &T::Filter<'_>) -> Result<Vec<JmapId>, StalwartError> {
        let method = format!("{}/query", T::NAME);
        let filter = serde_json::to_value(filter)?;
        let mut ids = Vec::new();
        let mut longest = 0;
        loop {
            let position = ids.len();
            let response = self.single(
                &method,
                json!({
                    "filter": filter,
                    "sort": [{ "property": "id", "isAscending": true }],
                    "position": position,
                }),
            )?;
            let echoed = response
                .args
                .get("position")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if usize::try_from(echoed).ok() != Some(position) {
                return Err(StalwartError::malformed(format!(
                    "{method} answered position {echoed} for {position}"
                )));
            }
            let page = response
                .args
                .get("ids")
                .and_then(Value::as_array)
                .ok_or_else(|| StalwartError::malformed("query response has no ids"))?;
            let received = page.len();
            ids.reserve(received);
            for id in page {
                let id = id
                    .as_str()
                    .ok_or_else(|| StalwartError::malformed("query id is not a string"))?;
                ids.push(JmapId::from(id));
            }
            if received == 0 || received < longest {
                return Ok(ids);
            }
            longest = received;
        }
    }

    pub fn get<T: XObject>(
        &self,
        ids: &[JmapId],
        properties: Option<&[&str]>,
    ) -> Result<Vec<T>, StalwartError> {
        self.get_as::<T, T>(ids, properties)
    }

    pub fn get_as<T: XObject, R: DeserializeOwned>(
        &self,
        ids: &[JmapId],
        properties: Option<&[&str]>,
    ) -> Result<Vec<R>, StalwartError> {
        let method = format!("{}/get", T::NAME);
        let chunk = usize::try_from(self.limits.max_objects_in_get.max(1)).unwrap_or(usize::MAX);
        let mut out = Vec::with_capacity(ids.len());
        for part in ids.chunks(chunk) {
            let mut args = Map::new();
            args.insert("ids".into(), serde_json::to_value(part)?);
            if let Some(properties) = properties {
                args.insert("properties".into(), serde_json::to_value(properties)?);
            }
            let response = self.single(&method, Value::Object(args))?;
            decode_list(&response, &mut out)?;
        }
        Ok(out)
    }

    pub fn set<T: XObject>(&self, ops: Vec<SetOp<'_, T>>) -> SetReport {
        let mut report = SetReport {
            outcomes: vec![Outcome::NotSent; ops.len()],
            method_errors: Vec::new(),
            error: None,
        };
        let mut encoded = match EncodedOp::encode_all(ops) {
            Ok(encoded) => encoded,
            Err(error) => {
                report.error = Some(error);
                return report;
            }
        };
        let method = format!("{}/set", T::NAME);
        let budget = Budget::new(&self.limits, &method);
        encoded.retain_mut(|op| {
            let fits = budget.fits_alone(op);
            if !fits {
                zeroize_value(&mut op.value);
                if let Some(outcome) = report.outcomes.get_mut(op.index) {
                    *outcome = Outcome::TooLarge;
                }
            }
            fits
        });
        let mut cursor = 0;
        let mut calls: Vec<Range<usize>> = Vec::new();
        while cursor < encoded.len() {
            cursor = budget.plan(&encoded, cursor, &mut calls);
            let Some(sent) = calls.first().zip(calls.last()).map(|(a, b)| a.start..b.end) else {
                break;
            };
            let mut request = Request::new();
            for (index, range) in calls.iter().enumerate() {
                let args = EncodedOp::call_args(encoded.get_mut(range.clone()).unwrap_or_default());
                request.call(method.as_str(), args, index.to_string());
            }
            for op in encoded.get(sent).unwrap_or_default() {
                if let Some(outcome) = report.outcomes.get_mut(op.index) {
                    *outcome = Outcome::Unknown;
                }
            }
            let result = self.send(&request, T::SET_TRACE);
            if T::SET_TRACE == BodyTrace::Redact {
                request.zeroize();
            }
            match result {
                Ok(responses) => {
                    let mut call_id = String::new();
                    for (index, range) in calls.iter().enumerate() {
                        call_id.clear();
                        let _ = write!(call_id, "{index}");
                        let Some(response) = responses.iter().find(|r| r.call_id == call_id) else {
                            continue;
                        };
                        let ops = encoded.get(range.clone()).unwrap_or_default();
                        report.absorb(response, ops);
                    }
                }
                Err(error) => {
                    encoded
                        .iter_mut()
                        .for_each(|op| zeroize_value(&mut op.value));
                    report.error = Some(error);
                    return report;
                }
            }
        }
        if T::SET_TRACE == BodyTrace::Redact {
            encoded
                .iter_mut()
                .for_each(|op| zeroize_value(&mut op.value));
        }
        report
    }

    pub fn action(&self, action: Action) -> Result<Value, StalwartError> {
        let mut response = self.single(
            &format!("{}/set", Action::NAME),
            json!({ "create": { ACTION_KEY: action } }),
        )?;
        if let Some(created) = response.args.pointer_mut(ACTION_CREATED) {
            return Ok(created.take());
        }
        let error = response
            .args
            .pointer(ACTION_NOT_CREATED)
            .map(SetError::decode)
            .ok_or_else(|| StalwartError::malformed("x:Action/set returned no outcome"))?;
        Err(StalwartError::Rejected {
            key: action.name().into(),
            error,
        })
    }
}

impl Budget {
    fn new(limits: &Limits, method: &str) -> Budget {
        Budget {
            max_size: usize::try_from(limits.max_size_request).unwrap_or(usize::MAX),
            max_calls: usize::try_from(limits.max_calls_in_request.max(1)).unwrap_or(1),
            per_call: usize::try_from(limits.max_objects_in_set.clamp(1, MAX_OBJECTS_PER_SET))
                .unwrap_or(1),
            call_overhead: CALL_OVERHEAD + method.len(),
        }
    }

    fn fits_alone(&self, op: &EncodedOp<'_>) -> bool {
        REQUEST_OVERHEAD
            .saturating_add(self.call_overhead)
            .saturating_add(op.size)
            <= self.max_size
    }

    fn plan<'a>(
        &self,
        ops: &[EncodedOp<'a>],
        mut cursor: usize,
        calls: &mut Vec<Range<usize>>,
    ) -> usize {
        calls.clear();
        let mut keys: HashSet<(Section, &'a str)> = HashSet::new();
        let mut request_size = REQUEST_OVERHEAD;
        while cursor < ops.len() && calls.len() < self.max_calls {
            let call_start = cursor;
            let mut call_size = self.call_overhead;
            let mut section = Section::Create;
            keys.clear();
            while let Some(op) = ops.get(cursor)
                && cursor - call_start < self.per_call
                && request_size + call_size + op.size <= self.max_size
                && op.section >= section
                && keys.insert((op.section, op.key))
            {
                section = op.section;
                call_size += op.size;
                cursor += 1;
            }
            if cursor == call_start {
                break;
            }
            request_size += call_size;
            calls.push(call_start..cursor);
        }
        cursor
    }
}

fn decode_list<T: DeserializeOwned>(
    response: &MethodCall,
    out: &mut Vec<T>,
) -> Result<(), StalwartError> {
    let list = response
        .args
        .get("list")
        .and_then(Value::as_array)
        .ok_or_else(|| StalwartError::malformed("get response has no list"))?;
    out.reserve(list.len());
    for item in list {
        out.push(T::deserialize(item)?);
    }
    Ok(())
}

impl SetReport {
    fn absorb(&mut self, response: &MethodCall, ops: &[EncodedOp<'_>]) {
        if let Err(error) = response.check_error() {
            let rejected = SetError::from(error);
            let outcome = if rejected.kind.rejected_before_execution() {
                Outcome::Rejected(rejected.clone())
            } else {
                Outcome::Unknown
            };
            for op in ops {
                if let Some(slot) = self.outcomes.get_mut(op.index) {
                    *slot = outcome.clone();
                }
            }
            self.method_errors.push(rejected);
            return;
        }
        let args = &response.args;
        let section = |name: &str| args.get(name).and_then(Value::as_object);
        let (created, not_created) = (section("created"), section("notCreated"));
        let (updated, not_updated) = (section("updated"), section("notUpdated"));
        let not_destroyed = section("notDestroyed");
        let destroyed: HashSet<&str> = args
            .get("destroyed")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        for op in ops {
            let Some(outcome) = self.outcomes.get_mut(op.index) else {
                continue;
            };
            let (done, failed) = match op.section {
                Section::Create => (
                    created
                        .and_then(|m| m.get(op.key))
                        .and_then(|c| c.get("id"))
                        .and_then(Value::as_str)
                        .map(|id| Outcome::Created(JmapId::from(id))),
                    not_created,
                ),
                Section::Update => (
                    updated
                        .is_some_and(|m| m.contains_key(op.key))
                        .then_some(Outcome::Updated),
                    not_updated,
                ),
                Section::Destroy => (
                    destroyed.contains(op.key).then_some(Outcome::Destroyed),
                    not_destroyed,
                ),
            };
            *outcome = done
                .or_else(|| {
                    failed
                        .and_then(|m| m.get(op.key))
                        .map(|error| Outcome::Rejected(SetError::decode(error)))
                })
                .unwrap_or(Outcome::Unknown);
        }
    }
}

fn encoded_len<T: Serialize + ?Sized>(value: &T) -> Result<usize, StalwartError> {
    let mut count = ByteCount(0);
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/stalwart/src/client/tests.rs"]
mod tests;
