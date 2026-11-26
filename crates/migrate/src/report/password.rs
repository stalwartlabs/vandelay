/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::{Deserialize, Serialize};
use vandelay_stalwart::provision::desired::CredentialPlan;

use crate::flow::id::named_ids;

const AUDIT_MARK: &str = "; password: ";
const CREATED: &str = "created";
const ADOPTED: &str = "adopted";

named_ids! {
    PasswordKind {
        Carry => "carry",
        Temporary => "temporary",
        External => "external",
        Settled => "settled",
    }
}

impl PasswordKind {
    pub const fn of(credential: &CredentialPlan) -> PasswordKind {
        match credential {
            CredentialPlan::Carry(_) => PasswordKind::Carry,
            CredentialPlan::Temporary { .. } => PasswordKind::Temporary,
            CredentialPlan::External => PasswordKind::External,
            CredentialPlan::Settled => PasswordKind::Settled,
        }
    }

    pub fn write_audit(self, detail: &mut String) {
        detail.push_str(AUDIT_MARK);
        detail.push_str(self.name());
    }

    pub fn audit_patterns(self) -> [String; 2] {
        [CREATED, ADOPTED].map(|head| {
            let mut pattern =
                String::with_capacity(head.len() + 1 + AUDIT_MARK.len() + self.name().len());
            pattern.push_str(head);
            pattern.push('%');
            self.write_audit(&mut pattern);
            pattern
        })
    }

    pub fn from_audit(detail: &str) -> Option<PasswordKind> {
        match detail.split_once(AUDIT_MARK) {
            Some((head, kind)) if head.starts_with(CREATED) || head.starts_with(ADOPTED) => {
                PasswordKind::from_name(kind.as_bytes())
            }
            None if detail.starts_with(ADOPTED) => Some(PasswordKind::Settled),
            _ => None,
        }
    }
}
