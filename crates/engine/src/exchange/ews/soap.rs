/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::fmt::Write;

use crate::exchange::ews::types::ServerVersion;
use crate::exchange::ews::xml::EwsRequest;
use crate::net::xml::XmlEscape;

const ENVELOPE_CAPACITY: usize = 512;

pub const NS_SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";
pub const NS_TYPES: &str = "http://schemas.microsoft.com/exchange/services/2006/types";
pub const NS_MESSAGES: &str = "http://schemas.microsoft.com/exchange/services/2006/messages";

pub const SOAP_ACTION_BASE: &str = "http://schemas.microsoft.com/exchange/services/2006/messages";

#[derive(Debug, Clone, Copy, Default)]
pub struct EnvelopeOptions<'a> {
    pub version: ServerVersion,
    pub impersonated_smtp: Option<&'a str>,
}

impl EnvelopeOptions<'_> {
    pub fn wrap(&self, request: &EwsRequest<'_>) -> String {
        let mut out = String::with_capacity(request.size_hint() + ENVELOPE_CAPACITY);
        let _ = write!(
            out,
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><soap:Envelope xmlns:soap=\"{NS_SOAP}\" xmlns:t=\"{NS_TYPES}\" xmlns:m=\"{NS_MESSAGES}\"><soap:Header><t:RequestServerVersion Version=\"{}\"/>",
            self.version.as_str()
        );
        if let Some(smtp) = self.impersonated_smtp {
            let _ = write!(
                out,
                "<t:ExchangeImpersonation><t:ConnectingSID><t:PrimarySmtpAddress>{}</t:PrimarySmtpAddress></t:ConnectingSID></t:ExchangeImpersonation>",
                XmlEscape(smtp)
            );
        }
        out.push_str("</soap:Header><soap:Body>");
        request.write_into(&mut out);
        out.push_str("</soap:Body></soap:Envelope>");
        out
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SoapAction<'a>(pub &'a str);

impl fmt::Display for SoapAction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{SOAP_ACTION_BASE}/{}\"", self.0)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/ews/soap/tests.rs"]
mod tests;
