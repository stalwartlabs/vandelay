/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;

use crate::flow::fields::FieldId;
use crate::flow::view::Issue;
use crate::plan::{Plan, Selection};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountsDraft {
    pub all: Option<bool>,
    pub csv: Option<PathBuf>,
    pub include_disabled: Option<bool>,
    pub include_empty: Option<bool>,
}

impl AccountsDraft {
    pub fn from_plan(plan: &Plan) -> AccountsDraft {
        let selection = &plan.selection;
        AccountsDraft {
            all: Some(selection.all),
            csv: selection.csv.clone(),
            include_disabled: Some(selection.include_disabled),
            include_empty: Some(selection.include_empty),
        }
    }

    pub fn fill_defaults(&mut self) {
        let defaults = Selection::default();
        self.all.get_or_insert(defaults.all);
        self.include_disabled
            .get_or_insert(defaults.include_disabled);
        self.include_empty.get_or_insert(defaults.include_empty);
    }

    pub fn build_into(self, plan: &mut Plan) -> Result<(), FieldId> {
        plan.selection = Selection {
            all: self.all.ok_or(FieldId::SelectionAll)?,
            csv: self.csv,
            include_disabled: self
                .include_disabled
                .ok_or(FieldId::SelectionIncludeDisabled)?,
            include_empty: self.include_empty.ok_or(FieldId::SelectionIncludeEmpty)?,
            account: plan.selection.account.take(),
        };
        Ok(())
    }

    pub fn check(_: &Plan, _: &mut Vec<Issue>) {}
}
