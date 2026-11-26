/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use vandelay_stalwart::provision::desired::EmailAddress;

use crate::flow::fields::FieldId;
use crate::flow::view::Issue;
use crate::plan::Plan;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountDraft {
    pub account: Option<EmailAddress>,
}

impl AccountDraft {
    pub fn from_plan(plan: &Plan) -> AccountDraft {
        AccountDraft {
            account: plan.selection.account.clone(),
        }
    }

    pub fn fill_defaults(&mut self) {}

    pub fn build_into(self, plan: &mut Plan) -> Result<(), FieldId> {
        plan.selection.account = self.account;
        Ok(())
    }

    pub fn check(_: &Plan, _: &mut Vec<Issue>) {}
}
