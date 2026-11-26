/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use clap::{ArgGroup, Args};
use url::Url;

pub const DEFAULT_BIND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8090);

pub const EXPOSURE: &str = "The web UI is not a public interface: a signed-in session acts with the privileges of this process and can make it read any file or environment variable this process can read and send it to a server the session names. It is for the administrator of this host only; never expose it to the internet.";

#[derive(Debug, Clone, Args)]
#[command(
    group(ArgGroup::new("served").required(true).args(["root", "project"])),
    after_help = EXPOSURE
)]
pub struct ServeArgs {
    #[arg(
        long,
        value_name = "DIR",
        help = "Serve every project under this directory"
    )]
    pub root: Option<PathBuf>,
    #[arg(long, value_name = "DIR", help = "Serve this one project")]
    pub project: Option<PathBuf>,
    #[arg(long, value_name = "ADDR:PORT", default_value_t = DEFAULT_BIND, help = "Address to listen on")]
    pub bind: SocketAddr,
    #[arg(
        long,
        help = "Serve HTTPS; without --tls-cert a self-signed certificate is generated and its SHA-256 fingerprint printed"
    )]
    pub tls: bool,
    #[arg(
        long,
        value_name = "PEM",
        requires = "tls_key",
        help = "Certificate chain (PEM); implies --tls"
    )]
    pub tls_cert: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PEM",
        requires = "tls_cert",
        help = "Private key (PEM)"
    )]
    pub tls_key: Option<PathBuf>,
    #[arg(
        long,
        value_name = "FILE",
        help = "File holding a sign-in password, accepted besides the one-time token"
    )]
    pub password_file: Option<PathBuf>,
    #[arg(
        long,
        value_name = "URL",
        help = "URL browsers use to reach this server, when it differs from the bind address"
    )]
    pub public_url: Option<Url>,
}
