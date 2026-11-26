/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DestroyOrder {
    LeafFirst,
    ById,
}

#[derive(Debug, Clone)]
pub(super) struct TargetObj<'t> {
    pub(super) id: &'t str,
    pub(super) matched: bool,
    pub(super) protected: bool,
    pub(super) may_delete: bool,
    pub(super) parent: Option<&'t str>,
}

impl<'t> TargetObj<'t> {
    pub(super) fn candidates(objs: &[TargetObj<'t>], order: DestroyOrder) -> Vec<String> {
        let by_id: HashMap<&str, &TargetObj<'_>> = objs.iter().map(|o| (o.id, o)).collect();
        let protected = TargetObj::protected_with_ancestors(objs, &by_id);
        let mut out: Vec<&TargetObj<'_>> = objs
            .iter()
            .filter(|o| !o.matched && o.may_delete && !protected.contains(o.id))
            .collect();
        match order {
            DestroyOrder::LeafFirst => {
                out.sort_by_cached_key(|o| (Reverse(o.depth(&by_id)), o.id));
            }
            DestroyOrder::ById => out.sort_unstable_by_key(|o| o.id),
        }
        out.into_iter().map(|o| o.id.to_owned()).collect()
    }

    fn protected_with_ancestors<'m>(
        objs: &'m [TargetObj<'t>],
        by_id: &HashMap<&str, &'m TargetObj<'t>>,
    ) -> HashSet<&'t str> {
        let mut protected = HashSet::new();
        for o in objs.iter().filter(|o| o.protected) {
            let mut cur = Some(o.id);
            while let Some(id) = cur {
                if !protected.insert(id) {
                    break;
                }
                cur = by_id
                    .get(id)
                    .and_then(|x| x.parent)
                    .filter(|p| by_id.contains_key(p));
            }
        }
        protected
    }

    fn depth(&self, by_id: &HashMap<&str, &TargetObj<'t>>) -> usize {
        let mut depth = 0;
        let mut cur = self.parent;
        let mut seen: HashSet<&str> = HashSet::new();
        while let Some(p) = cur {
            if !seen.insert(p) || !by_id.contains_key(p) {
                break;
            }
            depth += 1;
            cur = by_id.get(p).and_then(|o| o.parent);
        }
        depth
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/export/prune/tests.rs"]
mod tests;
