/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use vandelay_connect::model::Groupware;
use vandelay_engine::types::{ObjectType, ObjectTypes};

use super::selection::FolderFilter;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataPlan {
    #[serde(default = "enabled")]
    pub mail: bool,
    #[serde(default = "enabled")]
    pub calendars: bool,
    #[serde(default = "enabled")]
    pub contacts: bool,
    #[serde(default = "enabled")]
    pub files: bool,
    #[serde(default = "enabled")]
    pub sieve: bool,
    #[serde(default = "enabled")]
    pub rules: bool,
    #[serde(default = "enabled")]
    pub vacation: bool,
    #[serde(default = "enabled")]
    pub identities: bool,
    #[serde(default = "enabled")]
    pub forwarding: bool,
    #[serde(default)]
    pub skip_junk: bool,
    #[serde(default)]
    pub skip_trash: bool,
    #[serde(default)]
    pub subscribed_only: bool,
    #[serde(default, skip_serializing_if = "FolderFilter::is_empty")]
    pub folders: FolderFilter,
}

impl DataPlan {
    pub fn object_types(&self) -> Option<ObjectTypes> {
        if ObjectType::ALL.into_iter().all(|ty| self.selects(ty)) {
            return None;
        }
        let selected: Vec<ObjectType> = ObjectType::ALL
            .into_iter()
            .filter(|&ty| self.selects(ty))
            .collect();
        Some(ObjectTypes::from(selected))
    }

    pub const fn groupware(&self) -> Groupware {
        if self.calendars || self.contacts {
            Groupware::Read
        } else {
            Groupware::Skip
        }
    }

    pub(crate) const fn selects(&self, ty: ObjectType) -> bool {
        match ty {
            ObjectType::Mailbox => self.mail || self.rules || self.forwarding || self.sieve,
            ObjectType::Email => self.mail,
            ObjectType::Identity => self.identities,
            ObjectType::SieveScript => self.sieve,
            ObjectType::MailRule => self.rules || self.forwarding,
            ObjectType::AddressBook | ObjectType::ContactCard => self.contacts,
            ObjectType::Calendar | ObjectType::CalendarEvent | ObjectType::ParticipantIdentity => {
                self.calendars
            }
            ObjectType::FileNode => self.files,
        }
    }
}

const fn enabled() -> bool {
    true
}

impl Default for DataPlan {
    fn default() -> DataPlan {
        DataPlan {
            mail: true,
            calendars: true,
            contacts: true,
            files: true,
            sieve: true,
            rules: true,
            vacation: true,
            identities: true,
            forwarding: true,
            skip_junk: false,
            skip_trash: false,
            subscribed_only: false,
            folders: FolderFilter::default(),
        }
    }
}
