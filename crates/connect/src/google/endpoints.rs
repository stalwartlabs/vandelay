/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use url::Url;
use vandelay_engine::error::Error;
use vandelay_engine::import::google::{CALENDAR_API, PEOPLE_API};
use vandelay_engine::net::token::google::TOKEN_URL;

use crate::error::ConnectError;
use crate::plan::Cleartext;

pub const DIRECTORY: &str = "https://admin.googleapis.com/admin/directory/v1";
pub const GROUPS_SETTINGS: &str = "https://www.googleapis.com/groups/v1/groups";
pub const GMAIL: &str = "https://gmail.googleapis.com/gmail/v1";
pub const IMAP: &str = "imaps://imap.gmail.com:993";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub token: Box<str>,
    pub directory: Box<str>,
    pub groups_settings: Box<str>,
    pub gmail: Box<str>,
    pub calendar: Box<str>,
    pub people: Box<str>,
    pub imap: ImapEndpoint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapEndpoint {
    pub url: Url,
    pub cleartext: Cleartext,
}

impl Endpoints {
    pub fn google() -> Result<Endpoints, ConnectError> {
        Ok(Endpoints {
            token: TOKEN_URL.into(),
            directory: DIRECTORY.into(),
            groups_settings: GROUPS_SETTINGS.into(),
            gmail: GMAIL.into(),
            calendar: CALENDAR_API.into(),
            people: PEOPLE_API.into(),
            imap: ImapEndpoint::google()?,
        })
    }

    pub fn resolve() -> Result<Endpoints, ConnectError> {
        #[cfg(vandelay_tests)]
        if let Some(endpoints) = test_origin::endpoints()? {
            return Ok(endpoints);
        }
        Endpoints::google()
    }
}

impl ImapEndpoint {
    pub fn google() -> Result<ImapEndpoint, ConnectError> {
        Ok(ImapEndpoint {
            url: Url::parse(IMAP)
                .map_err(|_| Error::Usage(format!("{IMAP} is not a valid IMAP URL")))?,
            cleartext: Cleartext::Forbid,
        })
    }
}

#[cfg(vandelay_tests)]
pub mod test_origin {
    use url::Url;
    use vandelay_engine::error::Error;

    use super::{Endpoints, ImapEndpoint};
    use crate::error::ConnectError;
    use crate::plan::Cleartext;
    use crate::test_origin::origin;

    pub const ORIGIN: &str = "VANDELAY_TESTS_GOOGLE_ORIGIN";
    pub const IMAP: &str = "VANDELAY_TESTS_GOOGLE_IMAP";

    pub fn endpoints() -> Result<Option<Endpoints>, ConnectError> {
        derive(origin(ORIGIN, "http")?, origin(IMAP, "imap")?)
    }

    pub fn derive(http: Option<Url>, imap: Option<Url>) -> Result<Option<Endpoints>, ConnectError> {
        let Some(http) = http else {
            return match imap {
                Some(_) => Err(ConnectError::Engine(Error::Usage(format!(
                    "{IMAP} is honoured only together with {ORIGIN}"
                )))),
                None => Ok(None),
            };
        };
        let origin = http.as_str().trim_end_matches('/');
        let imap = match imap {
            Some(url) => ImapEndpoint {
                url,
                cleartext: Cleartext::Allow,
            },
            None => ImapEndpoint::google()?,
        };
        Ok(Some(Endpoints {
            token: format!("{origin}/token").into(),
            directory: format!("{origin}/admin/directory/v1").into(),
            groups_settings: format!("{origin}/groups/v1/groups").into(),
            gmail: format!("{origin}/gmail/v1").into(),
            calendar: format!("{origin}/calendar/v3").into(),
            people: format!("{origin}/people/v1").into(),
            imap,
        }))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/google/endpoints/tests.rs"]
mod tests;
