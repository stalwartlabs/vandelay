/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use encodify::base64::STANDARD;

const BASIC: &str = "Basic ";
const AUTHORIZATION: &str = "Authorization";

#[derive(Clone)]
pub enum Auth {
    Basic {
        user: String,
        password: String,
    },
    Bearer {
        token: String,
    },
    Header {
        name: Box<str>,
        value: String,
        user: String,
    },
}

impl Auth {
    pub fn header_name(&self) -> &str {
        match self {
            Auth::Basic { .. } | Auth::Bearer { .. } => AUTHORIZATION,
            Auth::Header { name, .. } => name,
        }
    }

    pub fn header_value(&self) -> String {
        match self {
            Auth::Basic { user, password } => {
                let credentials = format!("{user}:{password}");
                let mut header =
                    String::with_capacity(BASIC.len() + STANDARD.encoded_len(credentials.len()));
                header.push_str(BASIC);
                STANDARD.encode_append(credentials, &mut header);
                header
            }
            Auth::Bearer { token } => format!("Bearer {token}"),
            Auth::Header { value, .. } => value.clone(),
        }
    }
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Auth::Basic { user, .. } => f
                .debug_struct("Basic")
                .field("user", user)
                .finish_non_exhaustive(),
            Auth::Bearer { .. } => f.debug_struct("Bearer").finish_non_exhaustive(),
            Auth::Header { name, user, .. } => f
                .debug_struct("Header")
                .field("name", name)
                .field("user", user)
                .finish_non_exhaustive(),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/auth/tests.rs"]
mod tests;
