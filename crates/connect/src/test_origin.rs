/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#![cfg(vandelay_tests)]

use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::net::IpAddr;

use url::Url;
use vandelay_engine::error::Error;

use crate::error::ConnectError;

const LOCALHOST: &str = "localhost";

pub fn origin(variable: &'static str, scheme: &'static str) -> Result<Option<Url>, ConnectError> {
    env::var_os(variable)
        .map(|value| parse(variable, scheme, &value))
        .transpose()
}

pub fn parse(
    variable: &'static str,
    scheme: &'static str,
    value: &OsStr,
) -> Result<Url, ConnectError> {
    let refuse = || {
        ConnectError::Engine(Error::Usage(format!(
            "{variable} must be a loopback {scheme} origin such as {scheme}://127.0.0.1:8080"
        )))
    };
    let value = value.to_str().ok_or_else(refuse)?;
    let url = Url::parse(value).map_err(|_| refuse())?;
    let (Some(host), Some(port)) = (url.host_str(), url.port()) else {
        return Err(refuse());
    };
    let address = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    let loopback = match address.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host == LOCALHOST,
    };
    let mut canonical = String::with_capacity(value.len());
    let _ = write!(canonical, "{scheme}://{host}:{port}");
    if url.scheme() != scheme || !loopback || canonical != value {
        return Err(refuse());
    }
    Ok(url)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/connect/src/test_origin/tests.rs"]
mod tests;
