/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ops::Deref;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::Error;

macro_rules! object_types {
    ($($variant:ident => $token:literal, $jmap:literal, $table:literal, $urn:literal, $label:literal, $noun:literal;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum ObjectType {
            $($variant,)+
        }

        impl ObjectType {
            pub const ALL: [ObjectType; 11] = [$(ObjectType::$variant,)+];

            pub const fn index(self) -> usize {
                self as usize
            }

            pub const fn token(self) -> &'static str {
                match self {
                    $(ObjectType::$variant => $token,)+
                }
            }

            pub const fn jmap_name(self) -> &'static str {
                match self {
                    $(ObjectType::$variant => $jmap,)+
                }
            }

            pub const fn label(self) -> &'static str {
                match self {
                    $(ObjectType::$variant => $label,)+
                }
            }

            pub const fn noun(self) -> &'static str {
                match self {
                    $(ObjectType::$variant => $noun,)+
                }
            }

            pub const fn table(self) -> &'static str {
                match self {
                    $(ObjectType::$variant => $table,)+
                }
            }

            pub const fn capability_urn(self) -> &'static str {
                match self {
                    $(ObjectType::$variant => $urn,)+
                }
            }

            fn from_token(token: &str) -> Option<ObjectType> {
                hashify::map_ignore_case!(
                    token.as_bytes(),
                    ObjectType,
                    $($token => ObjectType::$variant,)+
                )
                .copied()
            }
        }
    };
}

object_types! {
    Mailbox => "mailbox", "Mailbox", "mailboxes", "urn:ietf:params:jmap:mail", "Mailboxes", "mailbox";
    Email => "email", "Email", "emails", "urn:ietf:params:jmap:mail", "Emails", "email";
    Identity => "identity", "Identity", "identities", "urn:ietf:params:jmap:submission", "Identities", "identity";
    SieveScript => "sievescript", "SieveScript", "sieve_scripts", "urn:ietf:params:jmap:sieve", "Sieve scripts", "sieve script";
    MailRule => "mailrule", "x:MailRule", "mail_rules", "urn:stalwart:jmap", "Mail rules", "mail rule";
    AddressBook => "addressbook", "AddressBook", "address_books", "urn:ietf:params:jmap:contacts", "Address books", "address book";
    ContactCard => "contactcard", "ContactCard", "contact_cards", "urn:ietf:params:jmap:contacts", "Contact cards", "contact card";
    Calendar => "calendar", "Calendar", "calendars", "urn:ietf:params:jmap:calendars", "Calendars", "calendar";
    CalendarEvent => "calendarevent", "CalendarEvent", "calendar_events", "urn:ietf:params:jmap:calendars", "Calendar events", "calendar event";
    ParticipantIdentity => "participantidentity", "ParticipantIdentity", "participant_identities", "urn:ietf:params:jmap:calendars", "Participant identities", "participant identity";
    FileNode => "filenode", "FileNode", "file_nodes", "urn:ietf:params:jmap:filenode", "File nodes", "file node";
}

impl FromStr for ObjectType {
    type Err = Error;

    fn from_str(token: &str) -> Result<ObjectType, Error> {
        ObjectType::from_token(token.trim()).ok_or_else(|| ObjectType::unknown(token))
    }
}

impl ObjectType {
    #[cold]
    fn unknown(token: &str) -> Error {
        let mut message = format!("unknown object type: {token}; the types are ");
        for (i, ty) in ObjectType::ALL.iter().enumerate() {
            if i > 0 {
                message.push_str(", ");
            }
            message.push_str(ty.token());
        }
        Error::Usage(message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectTypes(Vec<ObjectType>);

impl FromStr for ObjectTypes {
    type Err = Error;

    fn from_str(list: &str) -> Result<ObjectTypes, Error> {
        let mut out = Vec::new();
        ObjectTypes::extend_from_list(&mut out, list)?;
        Ok(ObjectTypes(out))
    }
}

impl ObjectTypes {
    pub fn from_lists(lists: &[String]) -> Result<Option<ObjectTypes>, Error> {
        let mut out = Vec::new();
        for list in lists {
            ObjectTypes::extend_from_list(&mut out, list)?;
        }
        Ok((!out.is_empty()).then_some(ObjectTypes(out)))
    }

    fn extend_from_list(out: &mut Vec<ObjectType>, list: &str) -> Result<(), Error> {
        let mut named = false;
        for token in list.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            let parsed = token.parse::<ObjectType>()?;
            named = true;
            if !out.contains(&parsed) {
                out.push(parsed);
            }
        }
        if named {
            Ok(())
        } else {
            Err(Error::Usage(
                "--objects given but resolved to an empty type list".to_owned(),
            ))
        }
    }
}

impl From<Vec<ObjectType>> for ObjectTypes {
    fn from(types: Vec<ObjectType>) -> ObjectTypes {
        let mut out = Vec::with_capacity(types.len());
        for ty in types {
            if !out.contains(&ty) {
                out.push(ty);
            }
        }
        ObjectTypes(out)
    }
}

impl Deref for ObjectTypes {
    type Target = [ObjectType];

    fn deref(&self) -> &[ObjectType] {
        &self.0
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/engine/src/types/tests.rs"]
mod tests;
