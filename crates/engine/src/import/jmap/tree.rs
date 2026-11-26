/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use serde_json::Value;

use crate::types::ObjectType;

pub(super) struct TreeOrder {
    pub(super) order: Vec<usize>,
    pub(super) orphans: Vec<usize>,
    pub(super) cycle_roots: Vec<usize>,
}

impl TreeOrder {
    pub(super) fn compute(
        items: &[(String, Option<String>)],
        is_known: impl Fn(&str) -> bool,
    ) -> TreeOrder {
        let index: HashMap<&str, usize> = items
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (id.as_str(), i))
            .collect();
        let mut order = Vec::with_capacity(items.len());
        let mut orphans = Vec::new();
        let mut cycle_roots = Vec::new();
        let mut placed = vec![false; items.len()];

        while order.len() < items.len() {
            let mut progressed = false;
            for (i, (_, parent)) in items.iter().enumerate() {
                if placed.get(i).copied().unwrap_or(true) {
                    continue;
                }
                let ready = match parent {
                    None => true,
                    Some(p) => match index.get(p.as_str()) {
                        Some(&pi) => placed.get(pi).copied().unwrap_or(false),
                        None => {
                            if !is_known(p) {
                                orphans.push(i);
                            }
                            true
                        }
                    },
                };
                if ready {
                    order.push(i);
                    if let Some(slot) = placed.get_mut(i) {
                        *slot = true;
                    }
                    progressed = true;
                }
            }
            if !progressed {
                let Some((root, _)) = items
                    .iter()
                    .zip(&placed)
                    .enumerate()
                    .filter(|(_, (_, placed))| !**placed)
                    .min_by(|(_, (a, _)), (_, (b, _))| a.0.cmp(&b.0))
                else {
                    break;
                };
                cycle_roots.push(root);
                order.push(root);
                if let Some(slot) = placed.get_mut(root) {
                    *slot = true;
                }
            }
        }

        TreeOrder {
            order,
            orphans,
            cycle_roots,
        }
    }

    pub(super) fn of_objects(
        ty: ObjectType,
        objects: &[Value],
        is_known: impl Fn(&str) -> bool,
    ) -> (Vec<usize>, Vec<String>) {
        if !ty.is_tree() {
            return ((0..objects.len()).collect(), Vec::new());
        }
        let items: Vec<(String, Option<String>)> = objects
            .iter()
            .map(|o| {
                (
                    o.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    o.get("parentId").and_then(Value::as_str).map(str::to_owned),
                )
            })
            .collect();
        let result = TreeOrder::compute(&items, is_known);
        let mut warnings = Vec::with_capacity(result.orphans.len() + result.cycle_roots.len());
        for (id, parent) in result.orphans.iter().filter_map(|&i| items.get(i)) {
            warnings.push(format!(
                "{} {id}: parent {} not present in batch or archive; inserting with NULL parent",
                ty.jmap_name(),
                parent.as_deref().unwrap_or("<unknown>"),
            ));
        }
        for (id, _) in result.cycle_roots.iter().filter_map(|&i| items.get(i)) {
            warnings.push(format!(
                "{} {id}: parent cycle detected; broken at this node",
                ty.jmap_name(),
            ));
        }
        (result.order, warnings)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/jmap/tree/tests.rs"]
mod tests;

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/jmap/tree/object_tests.rs"]
mod object_tests;
