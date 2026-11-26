/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::collections::BTreeMap;

use quick_xml::escape::unescape;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;

pub const ADMIN_PATH: &str = "service/admin/soap";
pub const MAIL_PATH: &str = "service/soap";
pub const BY_NAME: &str = "name";
pub const PERM_DENIED: &str = "service.PERM_DENIED";
pub const FAULT_STATUS: u16 = 500;
pub const MAX_FAULT_CHARS: usize = 500;
const ADMIN_NS: &str = "urn:zimbraAdmin";
const MAIL_NS: &str = "urn:zimbraMail";
const CONTEXT_NS: &str = "urn:zimbra";
const JSON_FORMAT: &str = "js";
const FAULT: &str = "Fault";
const XML_REASON_OPEN: &str = "<soap:Text";
const XML_REASON_CLOSE: &str = "</soap:Text>";
const XML_CODE_OPEN: &str = "<Code";
const XML_CODE_CLOSE: &str = "</Code>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Admin,
    Mail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Op {
    pub service: Service,
    pub request: &'static str,
    pub response: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route<'a> {
    Any,
    Server(&'a str),
    Account(&'a str),
}

impl Service {
    pub const fn path(self) -> &'static str {
        match self {
            Service::Admin => ADMIN_PATH,
            Service::Mail => MAIL_PATH,
        }
    }

    const fn namespace(self) -> &'static str {
        match self {
            Service::Admin => ADMIN_NS,
            Service::Mail => MAIL_NS,
        }
    }
}

macro_rules! ops {
    ($($service:ident { $($name:ident => $op:ident,)+ })+) => {
        $($(pub const $name: Op = Op {
            service: Service::$service,
            request: concat!(stringify!($op), "Request"),
            response: concat!(stringify!($op), "Response"),
        };)+)+
    };
}

ops! {
    Admin {
        AUTH => Auth,
        GET_ALL_DOMAINS => GetAllDomains,
        GET_ALL_SERVERS => GetAllServers,
        SEARCH_DIRECTORY => SearchDirectory,
        GET_DISTRIBUTION_LIST => GetDistributionList,
        GET_ALL_MAILBOXES => GetAllMailboxes,
        GET_ACCOUNT => GetAccount,
        DELEGATE_AUTH => DelegateAuth,
    }
    Mail {
        GET_FOLDER => GetFolder,
        GET_TAG => GetTag,
        NO_OP => NoOp,
        SEARCH => Search,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SoapError {
    #[error("{request}: {code}: {reason}")]
    Fault {
        request: &'static str,
        code: Box<str>,
        reason: Box<str>,
    },

    #[error("{request}: unexpected answer: {error}")]
    Malformed {
        request: &'static str,
        error: Box<str>,
    },

    #[error("{request}: http {status} without a SOAP answer")]
    Status { request: &'static str, status: u16 },
}

#[derive(Serialize)]
pub struct Envelope<'a, B: Serialize> {
    #[serde(rename = "Header")]
    header: Header<'a>,
    #[serde(rename = "Body")]
    body: Body<'a, B>,
}

#[derive(Serialize)]
struct Header<'a> {
    context: Context<'a>,
}

#[derive(Serialize)]
struct Context<'a> {
    #[serde(rename = "_jsns")]
    namespace: &'static str,
    format: Format,
    #[serde(rename = "authToken", skip_serializing_if = "Option::is_none")]
    auth_token: Option<Content<'a>>,
    #[serde(rename = "targetServer", skip_serializing_if = "Option::is_none")]
    target_server: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<By<'a>>,
}

#[derive(Serialize)]
struct Format {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Content<'a> {
    #[serde(rename = "_content", borrow)]
    pub value: Cow<'a, str>,
}

#[derive(Serialize)]
pub struct By<'a> {
    pub by: &'static str,
    #[serde(rename = "_content")]
    pub value: &'a str,
}

struct Body<'a, B> {
    op: Op,
    payload: &'a B,
}

#[derive(Serialize)]
struct Namespaced<'a, B> {
    #[serde(rename = "_jsns")]
    namespace: &'static str,
    #[serde(flatten)]
    payload: &'a B,
}

impl<B: Serialize> Serialize for Body<'_, B> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(
            self.op.request,
            &Namespaced {
                namespace: self.op.service.namespace(),
                payload: self.payload,
            },
        )?;
        map.end()
    }
}

impl<'a, B: Serialize> Envelope<'a, B> {
    pub fn new(op: Op, payload: &'a B, token: Option<&'a str>, route: Route<'a>) -> Self {
        let (target_server, account) = match route {
            Route::Any => (None, None),
            Route::Server(server) => (Some(server), None),
            Route::Account(name) => (
                None,
                Some(By {
                    by: BY_NAME,
                    value: name,
                }),
            ),
        };
        Envelope {
            header: Header {
                context: Context {
                    namespace: CONTEXT_NS,
                    format: Format { kind: JSON_FORMAT },
                    auth_token: token.map(|token| Content {
                        value: Cow::Borrowed(token),
                    }),
                    target_server,
                    account,
                },
            },
            body: Body { op, payload },
        }
    }
}

#[derive(Deserialize)]
struct Answer<'a> {
    #[serde(rename = "Body", borrow)]
    body: BTreeMap<Cow<'a, str>, &'a RawValue>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Fault {
    #[serde(rename = "Reason")]
    reason: FaultReason,
    #[serde(rename = "Detail")]
    detail: FaultDetail,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FaultReason {
    #[serde(rename = "Text")]
    text: Box<str>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FaultDetail {
    #[serde(rename = "Error")]
    error: FaultCode,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FaultCode {
    #[serde(rename = "Code")]
    code: Box<str>,
}

impl Fault {
    fn from_xml(body: &[u8]) -> Option<Fault> {
        let body = str::from_utf8(body).ok()?;
        let reason = xml_text(body, XML_REASON_OPEN, XML_REASON_CLOSE)?;
        let code = xml_text(body, XML_CODE_OPEN, XML_CODE_CLOSE).unwrap_or_default();
        Some(Fault {
            reason: FaultReason { text: reason },
            detail: FaultDetail {
                error: FaultCode { code },
            },
        })
    }

    fn into_error(self, op: Op) -> SoapError {
        let Fault {
            reason: FaultReason { text: reason },
            detail: FaultDetail {
                error: FaultCode { code },
            },
        } = self;
        SoapError::Fault {
            request: op.request,
            code,
            reason,
        }
    }
}

impl Op {
    pub fn answer<'a, T: Deserialize<'a>>(
        self,
        status: u16,
        body: &'a [u8],
    ) -> Result<T, SoapError> {
        let answer: Answer<'a> = serde_json::from_slice(body).map_err(|error| match status {
            FAULT_STATUS => match Fault::from_xml(body) {
                Some(fault) => fault.into_error(self),
                None => SoapError::Status {
                    request: self.request,
                    status,
                },
            },
            _ => SoapError::malformed(self, &error),
        })?;
        if let Some(raw) = answer.body.get(FAULT) {
            let fault: Fault = serde_json::from_str(raw.get())
                .map_err(|error| SoapError::malformed(self, &error))?;
            return Err(fault.into_error(self));
        }
        let raw = answer
            .body
            .get(self.response)
            .ok_or_else(|| SoapError::Malformed {
                request: self.request,
                error: format!("no {}", self.response).into(),
            })?;
        serde_json::from_str(raw.get()).map_err(|error| SoapError::malformed(self, &error))
    }
}

impl SoapError {
    fn malformed(op: Op, error: &serde_json::Error) -> SoapError {
        SoapError::Malformed {
            request: op.request,
            error: format!(
                "{:?} error at line {} column {}",
                error.classify(),
                error.line(),
                error.column()
            )
            .into(),
        }
    }
}

pub fn is_token_fault(code: &str) -> bool {
    hashify::set!(
        code.as_bytes(),
        "service.AUTH_EXPIRED",
        "service.AUTH_REQUIRED"
    )
}

fn xml_text(body: &str, open: &str, close: &str) -> Option<Box<str>> {
    let (_, element) = body.split_once(open)?;
    let (_, content) = element.split_once('>')?;
    let (raw, _) = content.split_once(close)?;
    let text = unescape(raw.trim()).ok()?;
    let text = text
        .char_indices()
        .nth(MAX_FAULT_CHARS)
        .and_then(|(end, _)| text.get(..end))
        .unwrap_or(&text);
    (!text.is_empty()).then(|| text.into())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/zimbra/soap/tests.rs"]
mod tests;
