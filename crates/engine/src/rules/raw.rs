/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::archive::sources::{SourceKind, Sources};
use crate::archive::{SourceId, Store};
use crate::error::Error;
use crate::sync::RunMode;

use super::ews::EwsRules;
use super::gmail::{self, GmailFilter};
use super::graph::{self, GraphRule};
use super::{Converted, MailboxIndex, RuleCaps};

#[derive(Debug, Clone)]
pub enum RawRules {
    Graph(Vec<GraphRule>),
    Ews(EwsRules),
    Gmail {
        filters: Vec<GmailFilter>,
        labels: Vec<(Box<str>, Box<str>)>,
    },
    Empty,
}

impl RawRules {
    pub fn convert(
        &self,
        store: Store<'_>,
        mode: RunMode,
        caps: RuleCaps,
    ) -> Result<Converted, Error> {
        match self {
            RawRules::Graph(rules) => {
                let mut index = MailboxIndex::from_graph(store)?;
                if mode == RunMode::DryRun {
                    index.assume_present();
                }
                Ok(graph::convert(rules, &index, caps))
            }
            RawRules::Ews(rules) => {
                let mut index = MailboxIndex::from_ews(store)?;
                if mode == RunMode::DryRun {
                    index.assume_present();
                }
                let mut converted = graph::convert(&rules.rules, &index, caps);
                let mut losses = rules.losses.clone();
                losses.append(&mut converted.losses);
                converted.losses = losses;
                Ok(converted)
            }
            RawRules::Gmail { filters, labels } => {
                let index = MailboxIndex::from_gmail(store, labels, mode)?;
                Ok(gmail::convert(filters, &index, labels, caps))
            }
            RawRules::Empty => Ok(Converted::default()),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            RawRules::Graph(rules) => rules.len(),
            RawRules::Ews(rules) => rules.rules.len() + rules.losses.len(),
            RawRules::Gmail { filters, .. } => filters.len(),
            RawRules::Empty => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Sources<'_> {
    pub(super) fn single(&self, kind: SourceKind) -> Result<Option<SourceId>, Error> {
        match self.of_kind(kind)?.as_slice() {
            [] => Ok(None),
            [source] => Ok(Some(*source)),
            [..] => Err(Error::SourceChange(format!(
                "the archive holds more than one {} source",
                kind.label()
            ))),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/rules/raw/tests.rs"]
mod tests;
