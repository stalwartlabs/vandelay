/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::flow::fields::FieldId;
use crate::flow::view::Issue;
use crate::plan::{DataPlan, FolderFilter, Plan};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataDraft {
    pub mail: Option<bool>,
    pub calendars: Option<bool>,
    pub contacts: Option<bool>,
    pub files: Option<bool>,
    pub sieve: Option<bool>,
    pub rules: Option<bool>,
    pub vacation: Option<bool>,
    pub identities: Option<bool>,
    pub forwarding: Option<bool>,
    pub skip_junk: Option<bool>,
    pub skip_trash: Option<bool>,
    pub subscribed_only: Option<bool>,
    pub include: Option<Vec<Box<str>>>,
    pub exclude: Option<Vec<Box<str>>>,
}

fn non_empty(list: &[Box<str>]) -> Option<Vec<Box<str>>> {
    (!list.is_empty()).then(|| list.to_vec())
}

impl DataDraft {
    pub fn from_plan(plan: &Plan) -> DataDraft {
        let data = &plan.data;
        DataDraft {
            mail: Some(data.mail),
            calendars: Some(data.calendars),
            contacts: Some(data.contacts),
            files: Some(data.files),
            sieve: Some(data.sieve),
            rules: Some(data.rules),
            vacation: Some(data.vacation),
            identities: Some(data.identities),
            forwarding: Some(data.forwarding),
            skip_junk: Some(data.skip_junk),
            skip_trash: Some(data.skip_trash),
            subscribed_only: Some(data.subscribed_only),
            include: non_empty(&data.folders.include),
            exclude: non_empty(&data.folders.exclude),
        }
    }

    pub fn fill_defaults(&mut self) {
        let defaults = DataPlan::default();
        for (leaf, default) in [
            (&mut self.mail, defaults.mail),
            (&mut self.calendars, defaults.calendars),
            (&mut self.contacts, defaults.contacts),
            (&mut self.files, defaults.files),
            (&mut self.sieve, defaults.sieve),
            (&mut self.rules, defaults.rules),
            (&mut self.vacation, defaults.vacation),
            (&mut self.identities, defaults.identities),
            (&mut self.forwarding, defaults.forwarding),
            (&mut self.skip_junk, defaults.skip_junk),
            (&mut self.skip_trash, defaults.skip_trash),
            (&mut self.subscribed_only, defaults.subscribed_only),
        ] {
            leaf.get_or_insert(default);
        }
    }

    pub fn build_into(self, plan: &mut Plan) -> Result<(), FieldId> {
        plan.data = DataPlan {
            mail: self.mail.ok_or(FieldId::DataMail)?,
            calendars: self.calendars.ok_or(FieldId::DataCalendars)?,
            contacts: self.contacts.ok_or(FieldId::DataContacts)?,
            files: self.files.ok_or(FieldId::DataFiles)?,
            sieve: self.sieve.ok_or(FieldId::DataSieve)?,
            rules: self.rules.ok_or(FieldId::DataRules)?,
            vacation: self.vacation.ok_or(FieldId::DataVacation)?,
            identities: self.identities.ok_or(FieldId::DataIdentities)?,
            forwarding: self.forwarding.ok_or(FieldId::DataForwarding)?,
            skip_junk: self.skip_junk.ok_or(FieldId::DataSkipJunk)?,
            skip_trash: self.skip_trash.ok_or(FieldId::DataSkipTrash)?,
            subscribed_only: self.subscribed_only.ok_or(FieldId::DataSubscribedOnly)?,
            folders: FolderFilter {
                include: self.include.unwrap_or_default(),
                exclude: self.exclude.unwrap_or_default(),
            },
        };
        Ok(())
    }

    pub fn check(_: &Plan, _: &mut Vec<Issue>) {}
}
