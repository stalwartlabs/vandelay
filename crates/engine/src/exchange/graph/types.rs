/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::error::Error;
use crate::exchange::mailbox::{MailboxKind as ExchangeMailboxKind, SyntheticAccountId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxKind {
    Primary,
    Archive,
}

impl MailboxKind {
    pub fn parse(value: &str) -> Result<MailboxKind, Error> {
        match ExchangeMailboxKind::parse(value) {
            Some(ExchangeMailboxKind::Primary) => Ok(MailboxKind::Primary),
            Some(ExchangeMailboxKind::Archive) => Err(MailboxKind::archive_refusal()),
            Some(ExchangeMailboxKind::PublicFolders) => Err(Error::Usage(
                "Microsoft Graph does not expose public folders. Run `vandelay import exchange-ews --mailbox-kind public-folders` instead.".to_owned(),
            )),
            None => Err(Error::Usage(format!(
                "--mailbox-kind must be primary, got {value:?}"
            ))),
        }
    }

    pub(crate) fn archive_refusal() -> Error {
        Error::Usage(
            "the Exchange Online archive mailbox is not reachable through Microsoft Graph; import it with exchange-ews".to_owned(),
        )
    }

    pub fn as_str(self) -> &'static str {
        ExchangeMailboxKind::from(self).as_str()
    }

    pub fn account_id(self, directory_id: &str) -> SyntheticAccountId<'_> {
        ExchangeMailboxKind::from(self).account_id(directory_id)
    }
}

impl From<MailboxKind> for ExchangeMailboxKind {
    fn from(kind: MailboxKind) -> ExchangeMailboxKind {
        match kind {
            MailboxKind::Primary => ExchangeMailboxKind::Primary,
            MailboxKind::Archive => ExchangeMailboxKind::Archive,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventBodyFormat {
    Text,
    Html,
}

impl EventBodyFormat {
    pub fn parse(value: &str) -> Result<EventBodyFormat, Error> {
        hashify::map!(
            value.as_bytes(),
            EventBodyFormat,
            "text" => EventBodyFormat::Text,
            "html" => EventBodyFormat::Html,
        )
        .copied()
        .ok_or_else(|| {
            Error::Usage(format!(
                "--event-body-format must be text | html, got {value:?}"
            ))
        })
    }

    pub fn prefer_value(self) -> &'static str {
        match self {
            EventBodyFormat::Text => "outlook.body-content-type=\"text\"",
            EventBodyFormat::Html => "outlook.body-content-type=\"html\"",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Mail,
    Calendar,
    Contacts,
    Files,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surfaces {
    pub mail: bool,
    pub calendar: bool,
    pub contacts: bool,
    pub files: bool,
}

impl Default for Surfaces {
    fn default() -> Self {
        Surfaces::ALL
    }
}

impl Surfaces {
    pub const ALL: Surfaces = Surfaces {
        mail: true,
        calendar: true,
        contacts: true,
        files: true,
    };

    pub const NONE: Surfaces = Surfaces {
        mail: false,
        calendar: false,
        contacts: false,
        files: false,
    };

    pub fn parse_list(list: &str) -> Result<Surfaces, Error> {
        let mut selected = Surfaces::NONE;
        for token in list.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            match hashify::map_ignore_case!(
                token.as_bytes(),
                Surface,
                "mail" => Surface::Mail,
                "calendar" => Surface::Calendar,
                "contacts" => Surface::Contacts,
                "files" => Surface::Files,
            ) {
                Some(Surface::Mail) => selected.mail = true,
                Some(Surface::Calendar) => selected.calendar = true,
                Some(Surface::Contacts) => selected.contacts = true,
                Some(Surface::Files) => selected.files = true,
                None => {
                    return Err(Error::Usage(format!(
                        "unknown surface: {token} (valid: mail, calendar, contacts, files)"
                    )));
                }
            }
        }
        if selected == Surfaces::NONE {
            return Err(Error::Usage(
                "--objects given but resolved to an empty surface list".to_owned(),
            ));
        }
        Ok(selected)
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedPrincipal {
    pub id: String,
    pub user_principal_name: String,
    pub mail: String,
}

impl ResolvedPrincipal {
    pub fn is_owner(&self, address: &str) -> bool {
        (self.mail.is_empty() && self.user_principal_name.is_empty())
            || self.mail.eq_ignore_ascii_case(address)
            || self.user_principal_name.eq_ignore_ascii_case(address)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/graph/types/tests.rs"]
mod tests;
