/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use crate::archive::LocalId;
use crate::sync::PlanCounts;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdDiff<K> {
    pub new: Vec<K>,
    pub present: Vec<(K, LocalId)>,
    pub vanished: Vec<(K, LocalId)>,
}

impl<K: Eq + Hash + Ord + Clone> IdDiff<K> {
    pub fn compute(server: impl IntoIterator<Item = K>, local: &HashMap<K, LocalId>) -> IdDiff<K> {
        let server = server.into_iter();
        let mut seen = HashSet::with_capacity(server.size_hint().0);
        let mut new = Vec::new();
        let mut present = Vec::with_capacity(local.len());
        for key in server {
            if seen.contains(&key) {
                continue;
            }
            match local.get(&key) {
                Some(&id) => present.push((key.clone(), id)),
                None => new.push(key.clone()),
            }
            seen.insert(key);
        }
        let mut vanished: Vec<(K, LocalId)> = local
            .iter()
            .filter(|(key, _)| !seen.contains(*key))
            .map(|(key, &id)| (key.clone(), id))
            .collect();
        vanished.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        IdDiff {
            new,
            present,
            vanished,
        }
    }

    pub fn is_unchanged(&self) -> bool {
        self.new.is_empty() && self.vanished.is_empty()
    }

    pub fn plan(&self) -> PlanCounts {
        PlanCounts {
            new: self.new.len() as u64,
            vanished: self.vanished.len() as u64,
            present: self.present.len() as u64,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/diff/tests.rs"]
mod tests;
