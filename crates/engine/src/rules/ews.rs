/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::mem;

use crate::archive::Store;
use crate::archive::sources::SourceKind;
use crate::error::Error;
use crate::exchange::ews::parse::{InboxRule, RuleState};
use crate::types::ObjectType;

use super::graph::{GraphRecipient, GraphRule};
use super::{LossEffect, LossReason, MailboxIndex, RuleLoss};

const NOT_SUPPORTED: &str = "Exchange reports that the rule cannot be read over EWS";
const IN_ERROR: &str = "Exchange reports the rule as in error";

#[derive(Debug, Clone, Default)]
pub struct LegacyDns(HashMap<Box<str>, Box<str>>);

#[derive(Debug, Clone, Default)]
pub struct EwsRules {
    pub rules: Vec<GraphRule>,
    pub losses: Vec<RuleLoss>,
}

impl LegacyDns {
    pub fn insert(&mut self, dn: &str, smtp: impl Into<Box<str>>) {
        self.0.insert(dn.to_ascii_lowercase().into(), smtp.into());
    }

    fn get(&self, dn: &str) -> Option<&str> {
        self.0
            .get(dn.to_ascii_lowercase().as_str())
            .map(AsRef::as_ref)
    }
}

impl EwsRules {
    pub fn adapt(parsed: Vec<InboxRule>, directory: &LegacyDns) -> EwsRules {
        let mut out = EwsRules {
            rules: Vec::with_capacity(parsed.len()),
            losses: Vec::new(),
        };
        let mut unresolved = Vec::new();
        for InboxRule {
            mut rule,
            state,
            negated,
            legacy,
        } in parsed
        {
            let dropped = match state {
                RuleState::NotSupported => Some(LossReason::Server(NOT_SUPPORTED)),
                RuleState::InError => Some(LossReason::Server(IN_ERROR)),
                RuleState::Readable => negated,
            };
            if let Some(reason) = dropped {
                out.lost(rule.display_name, LossEffect::RuleDropped, reason);
                continue;
            }
            if !legacy.is_empty() {
                unresolved.clear();
                let predicates = rule.conditions.iter_mut().chain(rule.exceptions.iter_mut());
                for list in
                    predicates.flat_map(|p| [&mut p.from_addresses, &mut p.sent_to_addresses])
                {
                    resolve(list, &legacy, directory, Unmapped::Collect(&mut unresolved));
                }
                if let Some(dn) = unresolved.first() {
                    let reason = LossReason::Recipient(dn.clone());
                    out.lost(rule.display_name, LossEffect::RuleDropped, reason);
                    continue;
                }
                if let Some(a) = &mut rule.actions {
                    for list in [
                        &mut a.forward_to,
                        &mut a.forward_as_attachment_to,
                        &mut a.redirect_to,
                    ] {
                        resolve(list, &legacy, directory, Unmapped::Keep);
                    }
                }
            }
            out.rules.push(rule);
        }
        out
    }

    fn lost(&mut self, rule: Box<str>, effect: LossEffect, reason: LossReason) {
        self.losses.push(RuleLoss {
            rule,
            effect,
            reason,
        });
    }
}

enum Unmapped<'a> {
    Collect(&'a mut Vec<Box<str>>),
    Keep,
}

fn resolve(
    list: &mut Vec<GraphRecipient>,
    legacy: &[Box<str>],
    directory: &LegacyDns,
    mut unmapped: Unmapped<'_>,
) {
    list.retain_mut(|recipient| {
        let Some(address) = recipient.email_address.address.as_mut() else {
            return true;
        };
        if !legacy.contains(address) {
            return true;
        }
        match directory.get(address) {
            Some(smtp) => {
                *address = smtp.into();
                true
            }
            None => match &mut unmapped {
                Unmapped::Collect(unresolved) => {
                    unresolved.push(mem::take(address));
                    false
                }
                Unmapped::Keep => true,
            },
        }
    });
}

impl MailboxIndex {
    pub(super) fn from_ews(store: Store<'_>) -> Result<MailboxIndex, Error> {
        let Some(source) = store.sources().single(SourceKind::ExchangeEws)? else {
            return Ok(MailboxIndex::default());
        };
        Ok(store
            .ews_ids(source)
            .all(ObjectType::Mailbox)?
            .into_values()
            .map(|row| (row.item_id, row.local_id))
            .collect())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/rules/ews/tests.rs"]
mod tests;
