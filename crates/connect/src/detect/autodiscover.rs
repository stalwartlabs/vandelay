/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use quick_xml::Reader;
use quick_xml::events::Event;
use serde::Deserialize;
use url::Url;
use vandelay_engine::net::xml::{Entity, XmlEscape};

use super::autoconfig::{Socket, TcpServer, server_host, server_port};
use super::push_capped;

const REQUEST_SCHEMA: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006";
const RESPONSE_SCHEMA: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a";
const AUTODISCOVER_V1: &str = "AutodiscoverV1";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pox {
    pub imap: Option<TcpServer>,
    pub ews: Option<Url>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct V2Answer {
    protocol: Box<str>,
    url: Box<str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Element {
    Autodiscover,
    Protocol,
    Type,
    Server,
    Port,
    Ssl,
    Encryption,
    EwsUrl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Imap,
    Internal,
    External,
    Other,
}

#[derive(Default)]
struct Protocol {
    kind: Option<Kind>,
    server: Option<Box<str>>,
    port: Option<u16>,
    ssl: Option<bool>,
    encryption: Option<Socket>,
    ews: Option<Url>,
}

impl Element {
    fn of(name: &str) -> Option<Element> {
        hashify::map!(name.as_bytes(), Element,
            "Autodiscover" => Element::Autodiscover,
            "Protocol" => Element::Protocol,
            "Type" => Element::Type,
            "Server" => Element::Server,
            "Port" => Element::Port,
            "SSL" => Element::Ssl,
            "Encryption" => Element::Encryption,
            "EwsUrl" => Element::EwsUrl,
        )
        .copied()
    }
}

impl Protocol {
    fn set(&mut self, element: Element, text: &str, domain: &str) {
        let text = text.trim();
        match element {
            Element::Type => {
                self.kind = Some(
                    hashify::map_ignore_case!(text.as_bytes(), Kind,
                        "IMAP" => Kind::Imap,
                        "EXCH" => Kind::Internal,
                        "EXPR" => Kind::External,
                    )
                    .copied()
                    .unwrap_or(Kind::Other),
                );
            }
            Element::Server => self.server = server_host(text, domain),
            Element::Port => self.port = server_port(text),
            Element::Ssl => {
                self.ssl = hashify::map_ignore_case!(text.as_bytes(), bool,
                    "on" => true,
                    "off" => false,
                )
                .copied();
            }
            Element::Encryption => {
                self.encryption = hashify::map_ignore_case!(text.as_bytes(), Socket,
                    "SSL" => Socket::Tls,
                    "TLS" => Socket::StartTls,
                    "None" => Socket::Plain,
                )
                .copied();
            }
            Element::EwsUrl => {
                self.ews = Url::parse(text).ok().filter(|url| url.scheme() == "https");
            }
            Element::Autodiscover | Element::Protocol => {}
        }
    }

    fn imap(self) -> Option<TcpServer> {
        let socket = self.encryption.unwrap_or(match self.ssl {
            Some(false) => Socket::Plain,
            Some(true) | None => Socket::Tls,
        });
        Some(TcpServer {
            host: self.server?,
            port: self.port?,
            socket,
        })
    }
}

impl Pox {
    pub fn request(address: &str) -> String {
        let mut body = String::with_capacity(320 + address.len());
        let _ = write!(
            body,
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <Autodiscover xmlns=\"{REQUEST_SCHEMA}\"><Request>\
             <EMailAddress>{}</EMailAddress>\
             <AcceptableResponseSchema>{RESPONSE_SCHEMA}</AcceptableResponseSchema>\
             </Request></Autodiscover>",
            XmlEscape(address)
        );
        body
    }

    pub fn parse(body: &[u8], domain: &str) -> Option<Pox> {
        let mut reader = Reader::from_reader(body);
        reader.config_mut().trim_text(true);
        let mut pox = Pox::default();
        let mut root = false;
        let mut protocol: Option<Protocol> = None;
        let mut internal: Option<Url> = None;
        let mut leaf: Option<Element> = None;
        let mut text = String::new();
        loop {
            match reader.read_event().ok()? {
                Event::Start(start) => {
                    leaf = None;
                    match Element::of(start.local_name().into_inner()) {
                        Some(Element::Autodiscover) => root = true,
                        Some(_) if !root => return None,
                        Some(Element::Protocol) => protocol = Some(Protocol::default()),
                        Some(element) if protocol.is_some() => {
                            leaf = Some(element);
                            text.clear();
                        }
                        _ => {}
                    }
                }
                Event::End(end) => {
                    let element = Element::of(end.local_name().into_inner());
                    if let (Some(done), Some(current)) = (leaf.take(), protocol.as_mut()) {
                        current.set(done, &text, domain);
                    } else if element == Some(Element::Protocol)
                        && let Some(done) = protocol.take()
                    {
                        match done.kind {
                            Some(Kind::Imap) if pox.imap.is_none() => pox.imap = done.imap(),
                            Some(Kind::External) if pox.ews.is_none() => pox.ews = done.ews,
                            Some(Kind::Internal) if internal.is_none() => internal = done.ews,
                            _ => {}
                        }
                    }
                }
                Event::Text(chunk) if leaf.is_some() => {
                    if !push_capped(&mut text, &chunk) {
                        leaf = None;
                    }
                }
                Event::CData(chunk) if leaf.is_some() => {
                    if !push_capped(&mut text, &chunk) {
                        leaf = None;
                    }
                }
                Event::GeneralRef(reference) if leaf.is_some() => {
                    if let Some(c) = Entity::from_ref(&reference)
                        && !push_capped(&mut text, c.encode_utf8(&mut [0; 4]))
                    {
                        leaf = None;
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        pox.ews = pox.ews.or(internal);
        root.then_some(pox)
    }

    pub fn is_empty(&self) -> bool {
        self.imap.is_none() && self.ews.is_none()
    }
}

pub fn v2_pox_url(body: &[u8], scheme: &str) -> Option<Url> {
    let answer: V2Answer = serde_json::from_slice(body).ok()?;
    if !answer.protocol.eq_ignore_ascii_case(AUTODISCOVER_V1) {
        return None;
    }
    Url::parse(&answer.url)
        .ok()
        .filter(|url| url.scheme() == scheme && url.host_str().is_some())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/detect/autodiscover/tests.rs"]
mod tests;
