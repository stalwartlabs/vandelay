/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use url::{Host, Url};
use vandelay_engine::net::stream::ConnectMode;
use vandelay_engine::net::xml::Entity;

use super::push_capped;

const DOMAIN_PLACEHOLDER: &str = "%EMAILDOMAIN%";
const PLACEHOLDER_PREFIX: &str = "%EMAIL";
const TYPE_ATTRIBUTE: &str = "type";
const WEB_SCHEMES: [&str; 2] = ["https", "http"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Socket {
    Tls,
    StartTls,
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpServer {
    pub host: Box<str>,
    pub port: u16,
    pub socket: Socket,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientConfig {
    pub imap: Option<TcpServer>,
    pub sieve: Option<TcpServer>,
    pub jmap: Option<Url>,
    pub caldav: Option<Url>,
    pub carddav: Option<Url>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Element {
    ClientConfig,
    IncomingServer,
    SetupServer,
    Calendar,
    Addressbook,
    Hostname,
    Port,
    SocketType,
    Url,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Imap,
    Jmap,
    Sieve,
    Caldav,
    Carddav,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leaf {
    Hostname,
    Port,
    SocketType,
    Url,
}

#[derive(Default)]
struct Server {
    host: Option<Box<str>>,
    port: Option<u16>,
    socket: Option<Socket>,
    url: Option<Url>,
}

struct Open {
    element: Element,
    section: Section,
    server: Server,
}

impl Element {
    fn of(name: &str) -> Option<Element> {
        hashify::map!(name.as_bytes(), Element,
            "clientConfig" => Element::ClientConfig,
            "incomingServer" => Element::IncomingServer,
            "setupServer" => Element::SetupServer,
            "calendar" => Element::Calendar,
            "addressbook" => Element::Addressbook,
            "hostname" => Element::Hostname,
            "port" => Element::Port,
            "socketType" => Element::SocketType,
            "url" => Element::Url,
        )
        .copied()
    }

    fn leaf(self) -> Option<Leaf> {
        match self {
            Element::Hostname => Some(Leaf::Hostname),
            Element::Port => Some(Leaf::Port),
            Element::SocketType => Some(Leaf::SocketType),
            Element::Url => Some(Leaf::Url),
            Element::ClientConfig
            | Element::IncomingServer
            | Element::SetupServer
            | Element::Calendar
            | Element::Addressbook => None,
        }
    }

    fn section(self, start: &BytesStart<'_>) -> Option<Section> {
        if self.leaf().is_some() || self == Element::ClientConfig {
            return None;
        }
        let kind = kind(start)?;
        let kind = kind.as_bytes();
        let section = match self {
            Element::IncomingServer => hashify::map_ignore_case!(kind, Section,
                "imap" => Section::Imap,
                "jmap" => Section::Jmap,
            ),
            Element::SetupServer => hashify::map_ignore_case!(kind, Section,
                "managesieve" => Section::Sieve,
            ),
            Element::Calendar => hashify::map_ignore_case!(kind, Section,
                "caldav" => Section::Caldav,
            ),
            Element::Addressbook => hashify::map_ignore_case!(kind, Section,
                "carddav" => Section::Carddav,
            ),
            _ => return None,
        };
        Some(section.copied().unwrap_or(Section::Other))
    }
}

impl Socket {
    pub const fn connect_mode(self) -> ConnectMode {
        match self {
            Socket::Tls => ConnectMode::ImplicitTls,
            Socket::StartTls => ConnectMode::StartTls,
            Socket::Plain => ConnectMode::Plain,
        }
    }

    pub fn from_autoconfig(text: &str) -> Option<Socket> {
        hashify::map_ignore_case!(text.as_bytes(), Socket,
            "SSL" => Socket::Tls,
            "STARTTLS" => Socket::StartTls,
            "plain" => Socket::Plain,
        )
        .copied()
    }
}

impl Server {
    fn tcp(self) -> Option<TcpServer> {
        let host = self.host?;
        let port = self.port?;
        Some(TcpServer {
            host,
            port,
            socket: self.socket?,
        })
    }
}

impl ClientConfig {
    pub fn parse(body: &[u8], domain: &str) -> Option<ClientConfig> {
        let mut reader = Reader::from_reader(body);
        reader.config_mut().trim_text(true);
        let mut config = ClientConfig::default();
        let mut root = false;
        let mut open: Option<Open> = None;
        let mut leaf: Option<Leaf> = None;
        let mut text = String::new();
        loop {
            match reader.read_event().ok()? {
                Event::Start(start) => {
                    let Some(element) = Element::of(start.local_name().into_inner()) else {
                        leaf = None;
                        continue;
                    };
                    if element == Element::ClientConfig {
                        root = true;
                        continue;
                    }
                    if !root {
                        return None;
                    }
                    if open.is_some() {
                        leaf = element.leaf();
                        text.clear();
                    } else if let Some(section) = element.section(&start) {
                        open = Some(Open {
                            element,
                            section,
                            server: Server::default(),
                        });
                    }
                }
                Event::End(end) => {
                    let element = Element::of(end.local_name().into_inner());
                    if let (Some(done), Some(current)) = (leaf.take(), open.as_mut()) {
                        current.server.set(done, &text, domain);
                        text.clear();
                    } else if let Some(current) =
                        open.take_if(|current| Some(current.element) == element)
                    {
                        config.add(current.section, current.server);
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
        root.then_some(config)
    }

    pub fn is_empty(&self) -> bool {
        self.imap.is_none()
            && self.sieve.is_none()
            && self.jmap.is_none()
            && self.caldav.is_none()
            && self.carddav.is_none()
    }

    fn add(&mut self, section: Section, server: Server) {
        match section {
            Section::Imap if self.imap.is_none() => self.imap = server.tcp(),
            Section::Sieve if self.sieve.is_none() => self.sieve = server.tcp(),
            Section::Jmap if self.jmap.is_none() => self.jmap = server.url,
            Section::Caldav if self.caldav.is_none() => self.caldav = server.url,
            Section::Carddav if self.carddav.is_none() => self.carddav = server.url,
            _ => {}
        }
    }
}

impl Server {
    fn set(&mut self, leaf: Leaf, text: &str, domain: &str) {
        let text = text.trim();
        match leaf {
            Leaf::Hostname => self.host = server_host(text, domain),
            Leaf::Port => self.port = server_port(text),
            Leaf::SocketType => self.socket = Socket::from_autoconfig(text),
            Leaf::Url => {
                self.url = expand(text, domain)
                    .and_then(|url| Url::parse(&url).ok())
                    .filter(|url| WEB_SCHEMES.contains(&url.scheme()) && url.host_str().is_some());
            }
        }
    }
}

fn kind<'a>(start: &'a BytesStart<'_>) -> Option<Cow<'a, str>> {
    let attribute = start.try_get_attribute(TYPE_ATTRIBUTE).ok()?;
    Some(attribute.map_or(Cow::Borrowed(""), |attribute| attribute.value))
}

pub fn server_host(text: &str, domain: &str) -> Option<Box<str>> {
    match Host::parse(&expand(text, domain)?).ok()? {
        Host::Domain(name) => Some(name.into_boxed_str()),
        Host::Ipv4(address) => Some(address.to_string().into_boxed_str()),
        Host::Ipv6(_) => None,
    }
}

pub fn server_port(text: &str) -> Option<u16> {
    text.parse::<u16>().ok().filter(|port| *port != 0)
}

fn expand<'a>(text: &'a str, domain: &str) -> Option<Cow<'a, str>> {
    let expanded = match text.contains(DOMAIN_PLACEHOLDER) {
        true => Cow::Owned(text.replace(DOMAIN_PLACEHOLDER, domain)),
        false => Cow::Borrowed(text),
    };
    (!expanded.is_empty() && !expanded.contains(PLACEHOLDER_PREFIX)).then_some(expanded)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/detect/autoconfig/tests.rs"]
mod tests;
