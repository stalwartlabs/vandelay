/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

use vandelay_engine::error::ExitStatus;

#[derive(Debug, thiserror::Error)]
pub enum WebError {
    #[error("binding {0} needs --tls: only a loopback address may serve plain HTTP")]
    PlainPublic(SocketAddr),
    #[error("binding the unspecified address {0} needs --public-url naming the host browsers use")]
    UnspecifiedNeedsPublicUrl(SocketAddr),
    #[error(
        "--public-url {0} must be an http or https URL with a host and no path, query or credentials"
    )]
    PublicUrl(Box<str>),
    #[error("--public-url {0} uses http while the server uses TLS, or https without --tls")]
    PublicUrlScheme(Box<str>),
    #[error("password file {path}: {source}")]
    PasswordFile { path: PathBuf, source: io::Error },
    #[error("password file {0} is empty")]
    PasswordEmpty(PathBuf),
    #[error("TLS file {path}: {reason}")]
    TlsFile { path: PathBuf, reason: Box<str> },
    #[error("TLS setup: {0}")]
    Tls(Box<str>),
    #[error("cannot bind {addr}: {source}")]
    Bind { addr: SocketAddr, source: io::Error },
    #[error("server runtime: {0}")]
    Runtime(io::Error),
    #[error("the system random source failed")]
    Random,
    #[error("project {path}: {reason}")]
    Project { path: PathBuf, reason: Box<str> },
}

impl WebError {
    pub const fn exit_status(&self) -> ExitStatus {
        match self {
            WebError::PlainPublic(_)
            | WebError::UnspecifiedNeedsPublicUrl(_)
            | WebError::PublicUrl(_)
            | WebError::PublicUrlScheme(_)
            | WebError::PasswordEmpty(_)
            | WebError::PasswordFile { .. }
            | WebError::TlsFile { .. }
            | WebError::Project { .. } => ExitStatus::Usage,
            WebError::Bind { .. } => ExitStatus::Connection,
            WebError::Tls(_) | WebError::Runtime(_) | WebError::Random => ExitStatus::Archive,
        }
    }
}
