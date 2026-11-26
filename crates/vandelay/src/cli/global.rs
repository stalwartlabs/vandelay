/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;

use clap::{ArgAction, Args};
use url::Url;

use vandelay_engine::error::Error;
#[cfg(vandelay_tests)]
use vandelay_engine::failpoint::Failpoints;
use vandelay_engine::logging::{Logger, Verbosity};
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::net::tls::CertFingerprint;
use vandelay_engine::sync::{RunMode, RunOptions};

#[derive(Args)]
pub(super) struct GlobalArgs {
    #[arg(
        short = 'j',
        long,
        value_name = "N",
        help = "Worker pool size (default: logical CPUs)"
    )]
    threads: Option<usize>,

    #[arg(long, help = "Compute and report the full plan; perform no writes")]
    dry_run: bool,

    #[arg(
        short = 'v',
        long,
        action = ArgAction::Count,
        conflicts_with = "quiet",
        help = "Increase log verbosity (repeatable, max -vvv)",
        long_help = "Increase log verbosity (repeatable, max -vvv).\n  \
            (default) per-type start/finish lines and a final summary\n  \
            -v   per-chunk progress, account resolution, retry notices\n  \
            -vv  every protocol call (method/command, target, status, timing)\n  \
            -vvv full request/response bodies and backoff delays (stderr)"
    )]
    verbose: u8,

    #[arg(
        short = 'q',
        long,
        help = "Quiet: warnings and errors only (verbosity level 0)"
    )]
    quiet: bool,

    #[arg(
        long,
        value_name = "N",
        default_value_t = 5,
        help = "Max retry attempts per request on transient failures"
    )]
    max_retries: u32,

    #[arg(
        long,
        help = "Accept self-signed / invalid TLS certificates (turns off all certificate checks; prefer --tls-pin)"
    )]
    allow_invalid_certs: bool,

    #[arg(
        long,
        value_name = "SHA256",
        conflicts_with = "allow_invalid_certs",
        help = "Trust the --url server's certificate (self-signed included) when its SHA-256 fingerprint matches; colons optional",
        long_help = "Trust the --url server's certificate, self-signed included, when its SHA-256 fingerprint matches (64 hex digits, colons optional). Other hosts are still verified. Read the fingerprint on the server with: openssl x509 -in cert.pem -noout -fingerprint -sha256"
    )]
    tls_pin: Option<CertFingerprint>,
}

impl GlobalArgs {
    pub(super) fn common_config(
        &self,
        archive: PathBuf,
        server: Option<&str>,
    ) -> Result<RunOptions, Error> {
        let tls = match (self.allow_invalid_certs, self.tls_pin) {
            (true, _) => TlsPolicy::AcceptInvalid,
            (false, Some(pin)) => {
                let url = server.and_then(|url| Url::parse(url).ok());
                let host = url.as_ref().and_then(Url::host_str).ok_or_else(|| {
                    Error::Usage("--tls-pin needs a server given with --url and a host name".into())
                })?;
                TlsPolicy::pinned(host, pin)
            }
            (false, None) => TlsPolicy::Verify,
        };
        let threads = self
            .threads
            .filter(|n| *n > 0)
            .unwrap_or_else(num_cpus::get)
            .max(1);
        let logger = Logger::from_verbosity(if self.quiet {
            Verbosity::Quiet
        } else {
            Verbosity::Verbose(self.verbose)
        });
        Ok(RunOptions {
            threads,
            mode: if self.dry_run {
                RunMode::DryRun
            } else {
                RunMode::Apply
            },
            max_retries: self.max_retries,
            tls,
            #[cfg(vandelay_tests)]
            failpoints: Failpoints::from_env(Failpoints::is_known)?,
            ..RunOptions::new(archive, logger)
        })
    }
}
