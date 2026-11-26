/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::num::NonZeroU32;
use std::str;

use super::ber::{
    BOOLEAN, BerError, ENUMERATED, INTEGER, OCTET_STRING, Reader, SEQUENCE, SET, Writer,
};
use super::error::LdapError;
use super::filter::Filter;
use crate::net::token::Secret;

const PROTOCOL_VERSION: u32 = 3;

const BIND_REQUEST: u8 = 0x60;
const BIND_RESPONSE: u8 = 0x61;
const UNBIND_REQUEST: u8 = 0x42;
const SEARCH_REQUEST: u8 = 0x63;
const SEARCH_ENTRY: u8 = 0x64;
const SEARCH_DONE: u8 = 0x65;
const SEARCH_REFERENCE: u8 = 0x73;
const EXTENDED_REQUEST: u8 = 0x77;
const EXTENDED_RESPONSE: u8 = 0x78;

const AUTH_SIMPLE: u8 = 0x80;
const EXTENDED_REQUEST_NAME: u8 = 0x80;
const REFERRAL: u8 = 0xA3;
const EXTENDED_RESPONSE_NAME: u8 = 0x8A;
const CONTROLS: u8 = 0xA0;

const NEVER_DEREF_ALIASES: u32 = 0;
const NO_LIMIT: u32 = 0;

pub const PAGED_RESULTS_OID: &[u8] = b"1.2.840.113556.1.4.319";
pub const START_TLS_OID: &[u8] = b"1.3.6.1.4.1.1466.20037";
pub const NOTICE_OF_DISCONNECTION_OID: &[u8] = b"1.3.6.1.4.1.1466.20036";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResultCode(pub u32);

impl ResultCode {
    pub const SUCCESS: ResultCode = ResultCode(0);
    pub const OPERATIONS_ERROR: ResultCode = ResultCode(1);
    pub const PROTOCOL_ERROR: ResultCode = ResultCode(2);
    pub const TIME_LIMIT_EXCEEDED: ResultCode = ResultCode(3);
    pub const SIZE_LIMIT_EXCEEDED: ResultCode = ResultCode(4);
    pub const AUTH_METHOD_NOT_SUPPORTED: ResultCode = ResultCode(7);
    pub const STRONGER_AUTH_REQUIRED: ResultCode = ResultCode(8);
    pub const REFERRAL: ResultCode = ResultCode(10);
    pub const ADMIN_LIMIT_EXCEEDED: ResultCode = ResultCode(11);
    pub const UNAVAILABLE_CRITICAL_EXTENSION: ResultCode = ResultCode(12);
    pub const CONFIDENTIALITY_REQUIRED: ResultCode = ResultCode(13);
    pub const NO_SUCH_OBJECT: ResultCode = ResultCode(32);
    pub const INVALID_DN_SYNTAX: ResultCode = ResultCode(34);
    pub const INAPPROPRIATE_AUTHENTICATION: ResultCode = ResultCode(48);
    pub const INVALID_CREDENTIALS: ResultCode = ResultCode(49);
    pub const INSUFFICIENT_ACCESS_RIGHTS: ResultCode = ResultCode(50);
    pub const BUSY: ResultCode = ResultCode(51);
    pub const UNAVAILABLE: ResultCode = ResultCode(52);
    pub const UNWILLING_TO_PERFORM: ResultCode = ResultCode(53);
    pub const OTHER: ResultCode = ResultCode(80);

    pub fn name(self) -> Option<&'static str> {
        Some(match self.0 {
            0 => "success",
            1 => "operationsError",
            2 => "protocolError",
            3 => "timeLimitExceeded",
            4 => "sizeLimitExceeded",
            5 => "compareFalse",
            6 => "compareTrue",
            7 => "authMethodNotSupported",
            8 => "strongerAuthRequired",
            10 => "referral",
            11 => "adminLimitExceeded",
            12 => "unavailableCriticalExtension",
            13 => "confidentialityRequired",
            14 => "saslBindInProgress",
            16 => "noSuchAttribute",
            17 => "undefinedAttributeType",
            18 => "inappropriateMatching",
            19 => "constraintViolation",
            20 => "attributeOrValueExists",
            21 => "invalidAttributeSyntax",
            32 => "noSuchObject",
            33 => "aliasProblem",
            34 => "invalidDNSyntax",
            36 => "aliasDereferencingProblem",
            48 => "inappropriateAuthentication",
            49 => "invalidCredentials",
            50 => "insufficientAccessRights",
            51 => "busy",
            52 => "unavailable",
            53 => "unwillingToPerform",
            54 => "loopDetect",
            64 => "namingViolation",
            65 => "objectClassViolation",
            66 => "notAllowedOnNonLeaf",
            67 => "notAllowedOnRDN",
            68 => "entryAlreadyExists",
            69 => "objectClassModsProhibited",
            71 => "affectsMultipleDSAs",
            80 => "other",
            _ => return None,
        })
    }

    pub fn is_auth_failure(self) -> bool {
        matches!(
            self,
            ResultCode::INAPPROPRIATE_AUTHENTICATION | ResultCode::INVALID_CREDENTIALS
        )
    }
}

impl fmt::Display for ResultCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => write!(f, "{name} ({})", self.0),
            None => write!(f, "unknown result code {}", self.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Base = 0,
    OneLevel = 1,
    Subtree = 2,
}

#[derive(Debug, Clone, Copy)]
pub struct Search<'a> {
    pub base: &'a str,
    pub scope: Scope,
    pub filter: &'a Filter,
    pub attributes: &'a [&'a str],
    pub page_size: NonZeroU32,
}

#[derive(Clone, Copy)]
pub enum Request<'a> {
    SimpleBind {
        dn: &'a str,
        password: &'a Secret,
    },
    Search {
        search: &'a Search<'a>,
        cookie: &'a [u8],
    },
    AbandonPaged {
        search: &'a Search<'a>,
        cookie: &'a [u8],
    },
    StartTls,
    Unbind,
}

impl Request<'_> {
    pub fn encode(&self, id: u32, w: &mut Writer) {
        w.clear();
        w.nest(SEQUENCE, |w| {
            w.unsigned(INTEGER, id);
            match *self {
                Request::SimpleBind { dn, password } => w.nest(BIND_REQUEST, |w| {
                    w.unsigned(INTEGER, PROTOCOL_VERSION);
                    w.octets(OCTET_STRING, dn.as_bytes());
                    w.octets(AUTH_SIMPLE, password.expose().as_bytes());
                }),
                Request::Search { search, cookie } => {
                    search.encode(w);
                    Request::paged_control(w, search.page_size.get(), cookie);
                }
                Request::AbandonPaged { search, cookie } => {
                    search.encode(w);
                    Request::paged_control(w, 0, cookie);
                }
                Request::StartTls => w.nest(EXTENDED_REQUEST, |w| {
                    w.octets(EXTENDED_REQUEST_NAME, START_TLS_OID);
                }),
                Request::Unbind => w.octets(UNBIND_REQUEST, &[]),
            }
        });
    }

    fn paged_control(w: &mut Writer, size: u32, cookie: &[u8]) {
        w.nest(CONTROLS, |w| {
            w.nest(SEQUENCE, |w| {
                w.octets(OCTET_STRING, PAGED_RESULTS_OID);
                w.nest(OCTET_STRING, |w| {
                    w.nest(SEQUENCE, |w| {
                        w.unsigned(INTEGER, size);
                        w.octets(OCTET_STRING, cookie);
                    });
                });
            });
        });
    }
}

impl fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Request::SimpleBind { dn, .. } => f
                .debug_struct("SimpleBind")
                .field("dn", dn)
                .field("password", &"<redacted>")
                .finish(),
            Request::Search { search, cookie } => f
                .debug_struct("Search")
                .field("search", search)
                .field("cookie", cookie)
                .finish(),
            Request::AbandonPaged { search, cookie } => f
                .debug_struct("AbandonPaged")
                .field("search", search)
                .field("cookie", cookie)
                .finish(),
            Request::StartTls => f.write_str("StartTls"),
            Request::Unbind => f.write_str("Unbind"),
        }
    }
}

impl Search<'_> {
    fn encode(&self, w: &mut Writer) {
        w.nest(SEARCH_REQUEST, |w| {
            w.octets(OCTET_STRING, self.base.as_bytes());
            w.unsigned(ENUMERATED, self.scope as u32);
            w.unsigned(ENUMERATED, NEVER_DEREF_ALIASES);
            w.unsigned(INTEGER, NO_LIMIT);
            w.unsigned(INTEGER, NO_LIMIT);
            w.boolean(BOOLEAN, false);
            self.filter.encode(w);
            w.nest(SEQUENCE, |w| {
                for attr in self.attributes {
                    w.octets(OCTET_STRING, attr.as_bytes());
                }
            });
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LdapResult<'a> {
    pub code: ResultCode,
    pub matched_dn: &'a [u8],
    pub diagnostic: &'a [u8],
}

impl<'a> LdapResult<'a> {
    fn decode(r: &mut Reader<'a>) -> Result<LdapResult<'a>, BerError> {
        let code = ResultCode(r.unsigned(ENUMERATED)?);
        let matched_dn = r.expect(OCTET_STRING)?;
        let diagnostic = r.expect(OCTET_STRING)?;
        r.optional(REFERRAL)?;
        Ok(LdapResult {
            code,
            matched_dn,
            diagnostic,
        })
    }

    pub fn is_success(&self) -> bool {
        self.code == ResultCode::SUCCESS
    }

    pub fn diagnostic_text(&self) -> Box<str> {
        String::from_utf8_lossy(self.diagnostic).into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry<'a> {
    dn: &'a [u8],
    attributes: Vec<Attribute<'a>>,
}

impl<'a> Entry<'a> {
    fn decode(r: &mut Reader<'a>) -> Result<Entry<'a>, BerError> {
        let dn = r.expect(OCTET_STRING)?;
        let mut list = r.constructed(SEQUENCE)?;
        let mut attributes = Vec::new();
        while !list.is_empty() {
            let mut partial = list.constructed(SEQUENCE)?;
            let name =
                str::from_utf8(partial.expect(OCTET_STRING)?).map_err(|_| BerError::BadString)?;
            let mut values = partial.constructed(SET)?;
            let raw = values;
            while !values.is_empty() {
                values.expect(OCTET_STRING)?;
            }
            attributes.push(Attribute {
                name,
                values: Values(raw),
            });
        }
        Ok(Entry { dn, attributes })
    }

    pub fn dn(&self) -> &'a [u8] {
        self.dn
    }

    pub fn dn_text(&self) -> Result<&'a str, str::Utf8Error> {
        str::from_utf8(self.dn)
    }

    pub fn attributes(&self) -> &[Attribute<'a>] {
        &self.attributes
    }

    pub fn attribute(&self, name: &str) -> Option<&Attribute<'a>> {
        self.attributes
            .iter()
            .find(|attr| attr.name.eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute<'a> {
    name: &'a str,
    values: Values<'a>,
}

impl<'a> Attribute<'a> {
    pub fn name(&self) -> &'a str {
        self.name
    }

    pub fn values(&self) -> Values<'a> {
        self.values.clone()
    }

    pub fn texts(&self) -> impl Iterator<Item = Result<&'a str, str::Utf8Error>> + use<'a> {
        self.values().map(str::from_utf8)
    }
}

#[derive(Debug, Clone)]
pub struct Values<'a>(Reader<'a>);

impl PartialEq for Values<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.clone().eq(other.clone())
    }
}

impl Eq for Values<'_> {}

impl<'a> Iterator for Values<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.0.is_empty() {
            None
        } else {
            self.0.expect(OCTET_STRING).ok()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagedResponse<'a> {
    pub estimate: u32,
    pub cookie: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op<'a> {
    Bind(LdapResult<'a>),
    SearchEntry(Entry<'a>),
    SearchReference,
    SearchDone(LdapResult<'a>),
    Extended {
        result: LdapResult<'a>,
        name: Option<&'a [u8]>,
    },
    Skipped(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message<'a> {
    pub id: u32,
    pub op: Op<'a>,
    pub paged: Option<PagedResponse<'a>>,
}

impl<'a> Message<'a> {
    pub fn decode(frame: &'a [u8]) -> Result<Message<'a>, BerError> {
        let mut outer = Reader::new(frame);
        let mut envelope = outer.constructed(SEQUENCE)?;
        outer.finish()?;
        let id = envelope.unsigned(INTEGER)?;
        let (tag, body) = envelope.any()?;
        let op = match tag {
            BIND_RESPONSE => Op::Bind(LdapResult::decode(&mut envelope.nested(body)?)?),
            SEARCH_ENTRY => Op::SearchEntry(Entry::decode(&mut envelope.nested(body)?)?),
            SEARCH_REFERENCE => Op::SearchReference,
            SEARCH_DONE => Op::SearchDone(LdapResult::decode(&mut envelope.nested(body)?)?),
            EXTENDED_RESPONSE => {
                let mut r = envelope.nested(body)?;
                let result = LdapResult::decode(&mut r)?;
                let name = r.optional(EXTENDED_RESPONSE_NAME)?;
                Op::Extended { result, name }
            }
            other => Op::Skipped(other),
        };
        let paged = match envelope.optional(CONTROLS)? {
            Some(controls) => Message::paged(envelope.nested(controls)?)?,
            None => None,
        };
        Ok(Message { id, op, paged })
    }

    fn paged(mut controls: Reader<'a>) -> Result<Option<PagedResponse<'a>>, BerError> {
        while !controls.is_empty() {
            let mut control = controls.constructed(SEQUENCE)?;
            if control.expect(OCTET_STRING)? != PAGED_RESULTS_OID {
                continue;
            }
            control.optional(BOOLEAN)?;
            let value = control.expect(OCTET_STRING)?;
            let mut outer = control.nested(value)?;
            let mut paged = outer.constructed(SEQUENCE)?;
            return Ok(Some(PagedResponse {
                estimate: paged.unsigned(INTEGER)?,
                cookie: paged.expect(OCTET_STRING)?,
            }));
        }
        Ok(None)
    }

    pub fn disconnection(&self) -> Option<LdapError> {
        match self.op {
            Op::Extended {
                result,
                name: Some(NOTICE_OF_DISCONNECTION_OID),
            } => Some(LdapError::Disconnected {
                code: result.code,
                diagnostic: result.diagnostic_text(),
            }),
            _ => None,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/ldap/proto/tests.rs"]
mod tests;
