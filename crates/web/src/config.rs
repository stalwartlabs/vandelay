/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use url::Url;
use zeroize::Zeroizing;

use crate::args::ServeArgs;
use crate::error::WebError;

const LOCALHOST: &str = "localhost";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Served {
    Root(PathBuf),
    Project(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsSource {
    Files { cert: PathBuf, key: PathBuf },
    SelfSigned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    pub const fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowed {
    pub host: Box<str>,
    pub origin: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origins {
    allowed: Box<[Allowed]>,
}

impl Origins {
    pub fn host(&self, host: &[u8]) -> bool {
        self.allowed
            .iter()
            .any(|allowed| allowed.host.as_bytes().eq_ignore_ascii_case(host))
    }

    pub fn origin(&self, origin: &[u8]) -> bool {
        self.allowed
            .iter()
            .any(|allowed| allowed.origin.as_bytes().eq_ignore_ascii_case(origin))
    }

    fn new(scheme: Scheme, public: Option<&Url>, bind: SocketAddr) -> Result<Origins, WebError> {
        let ip = bind.ip();
        let mut allowed = Vec::with_capacity(5);
        if let Some(url) = public {
            allowed.push(Allowed::public(url, scheme)?);
        }
        let default_port = bind.port() == scheme.default_port();
        let mut host = String::with_capacity(48);
        if !ip.is_unspecified() {
            let _ = write!(host, "{bind}");
            allowed.push(Allowed::new(scheme, &host));
            if default_port {
                host.clear();
                let _ = match ip {
                    IpAddr::V4(v4) => write!(host, "{v4}"),
                    IpAddr::V6(v6) => write!(host, "[{v6}]"),
                };
                allowed.push(Allowed::new(scheme, &host));
            }
        }
        if ip.is_loopback() {
            host.clear();
            let _ = write!(host, "{LOCALHOST}:{}", bind.port());
            allowed.push(Allowed::new(scheme, &host));
            if default_port {
                allowed.push(Allowed::new(scheme, LOCALHOST));
            }
        }
        Ok(Origins {
            allowed: allowed.into_boxed_slice(),
        })
    }

    pub fn first(&self) -> Option<&Allowed> {
        self.allowed.first()
    }
}

#[derive(Debug, Clone)]
pub struct PasswordHash(blake3::Hash);

impl PasswordHash {
    pub fn read(path: PathBuf) -> Result<PasswordHash, WebError> {
        let text =
            fs::read(&path)
                .map(Zeroizing::new)
                .map_err(|source| WebError::PasswordFile {
                    path: path.clone(),
                    source,
                })?;
        let line = text.strip_suffix(b"\n").map_or(text.as_slice(), |rest| {
            rest.strip_suffix(b"\r").unwrap_or(rest)
        });
        if line.is_empty() {
            return Err(WebError::PasswordEmpty(path));
        }
        Ok(PasswordHash(blake3::hash(line)))
    }

    pub fn matches(&self, input: &[u8]) -> bool {
        blake3::hash(input) == self.0
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub served: Served,
    pub bind: SocketAddr,
    pub tls: Option<TlsSource>,
    pub password: Option<PasswordHash>,
    pub origins: Origins,
    pub public: Option<Url>,
}

impl Config {
    pub fn from_args(args: ServeArgs) -> Result<Config, WebError> {
        let served = match (args.root, args.project) {
            (_, Some(project)) => Served::Project(project),
            (Some(root), None) => Served::Root(root),
            (None, None) => {
                return Err(WebError::Project {
                    path: PathBuf::new(),
                    reason: "give --root or --project".into(),
                });
            }
        };
        let tls = match (args.tls_cert, args.tls_key) {
            (Some(cert), Some(key)) => Some(TlsSource::Files { cert, key }),
            _ if args.tls => Some(TlsSource::SelfSigned),
            _ => None,
        };
        let scheme = match tls {
            Some(_) => Scheme::Https,
            None => Scheme::Http,
        };
        let ip = args.bind.ip();
        if tls.is_none() && !ip.is_loopback() {
            return Err(WebError::PlainPublic(args.bind));
        }
        if ip.is_unspecified() && args.public_url.is_none() {
            return Err(WebError::UnspecifiedNeedsPublicUrl(args.bind));
        }
        let origins = Origins::new(scheme, args.public_url.as_ref(), args.bind)?;
        let password = args.password_file.map(PasswordHash::read).transpose()?;
        Ok(Config {
            served,
            bind: args.bind,
            tls,
            password,
            origins,
            public: args.public_url,
        })
    }

    pub fn secure(&self) -> bool {
        self.tls.is_some()
    }

    pub fn scheme(&self) -> Scheme {
        match self.tls {
            Some(_) => Scheme::Https,
            None => Scheme::Http,
        }
    }

    pub fn bound(mut self, local: SocketAddr) -> Result<Config, WebError> {
        if local != self.bind {
            self.origins = Origins::new(self.scheme(), self.public.as_ref(), local)?;
            self.bind = local;
        }
        Ok(self)
    }
}

impl Allowed {
    fn new(scheme: Scheme, host: &str) -> Allowed {
        let mut origin = String::with_capacity(scheme.as_str().len() + 3 + host.len());
        origin.push_str(scheme.as_str());
        origin.push_str("://");
        origin.push_str(host);
        origin.make_ascii_lowercase();
        Allowed {
            host: host.to_ascii_lowercase().into_boxed_str(),
            origin: origin.into_boxed_str(),
        }
    }

    fn public(url: &Url, scheme: Scheme) -> Result<Allowed, WebError> {
        let refused = || WebError::PublicUrl(url.as_str().into());
        let host = url.host_str().ok_or_else(refused)?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err(refused());
        }
        if url.scheme() != scheme.as_str() {
            return Err(WebError::PublicUrlScheme(url.as_str().into()));
        }
        match url.port() {
            Some(port) => {
                let mut authority = String::with_capacity(host.len() + 6);
                let _ = write!(authority, "{host}:{port}");
                Ok(Allowed::new(scheme, &authority))
            }
            None => Ok(Allowed::new(scheme, host)),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/web/src/config/tests.rs"]
mod tests;
