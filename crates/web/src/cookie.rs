/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use axum::http::HeaderMap;
use axum::http::header::COOKIE;

pub const SESSION: &str = "vandelay_session";
pub const SESSION_SECURE: &str = "__Host-vandelay_session";
pub const THEME: &str = "vandelay_theme";
const THEME_MAX_AGE: u32 = 365 * 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    pub fn parse(value: &[u8]) -> Option<Theme> {
        hashify::map!(value, Theme, "light" => Theme::Light, "dark" => Theme::Dark).copied()
    }

    pub const fn name(self) -> Option<&'static str> {
        match self {
            Theme::System => None,
            Theme::Light => Some("light"),
            Theme::Dark => Some("dark"),
        }
    }

    pub fn of(headers: &HeaderMap) -> Theme {
        find(headers, THEME)
            .and_then(|value| Theme::parse(value.as_bytes()))
            .unwrap_or_default()
    }

    pub fn set_cookie(self, transport: Transport) -> String {
        let value = self.name().unwrap_or_default();
        let secure = match transport {
            Transport::Plain => "",
            Transport::Tls => "; Secure",
        };
        format!(
            "{THEME}={value}; Path=/; SameSite=Strict; HttpOnly; Max-Age={THEME_MAX_AGE}{secure}"
        )
    }
}

pub fn find<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Plain,
    Tls,
}

impl Transport {
    pub const fn session_name(self) -> &'static str {
        match self {
            Transport::Plain => SESSION,
            Transport::Tls => SESSION_SECURE,
        }
    }

    pub fn session_cookie(self, value: &str) -> String {
        let name = self.session_name();
        match self {
            Transport::Plain => format!("{name}={value}; Path=/; HttpOnly; SameSite=Strict"),
            Transport::Tls => format!("{name}={value}; Path=/; HttpOnly; SameSite=Strict; Secure"),
        }
    }

    pub fn clear_session(self) -> String {
        let mut cookie = self.session_cookie("");
        cookie.push_str("; Max-Age=0");
        cookie
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/web/src/cookie/tests.rs"]
mod tests;
