/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cmp::Reverse;
use std::collections::HashMap;
use std::hash::Hash;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DanglingParent {
    Counts,
    Ignored,
}

#[derive(Debug, Clone)]
pub struct ParentMap<K> {
    parents: HashMap<K, Option<K>>,
    dangling: DanglingParent,
}

impl<K: Eq + Hash> ParentMap<K> {
    pub fn new(dangling: DanglingParent) -> ParentMap<K> {
        ParentMap {
            parents: HashMap::new(),
            dangling,
        }
    }

    pub fn with_capacity(dangling: DanglingParent, capacity: usize) -> ParentMap<K> {
        ParentMap {
            parents: HashMap::with_capacity(capacity),
            dangling,
        }
    }

    pub fn insert(&mut self, child: K, parent: Option<K>) {
        self.parents.insert(child, parent);
    }

    pub fn parent(&self, child: &K) -> Option<&K> {
        self.parents.get(child).and_then(Option::as_ref)
    }

    pub fn depth(&self, key: &K) -> usize {
        self.depth_with(key, &mut Vec::new())
    }

    fn depth_with<'s>(&'s self, key: &K, seen: &mut Vec<&'s K>) -> usize {
        seen.clear();
        let mut depth = 0;
        let mut next = self.parent(key);
        while let Some(parent) = next {
            if self.dangling == DanglingParent::Ignored && !self.parents.contains_key(parent) {
                break;
            }
            depth += 1;
            if parent == key || seen.contains(&parent) {
                break;
            }
            seen.push(parent);
            next = self.parent(parent);
        }
        depth
    }

    pub fn parents_first<T>(&self, items: &mut [T], key: impl Fn(&T) -> &K) {
        let mut seen = Vec::new();
        items.sort_by_cached_key(|item| self.depth_with(key(item), &mut seen));
    }

    pub fn children_first<T>(&self, items: &mut [T], key: impl Fn(&T) -> &K) {
        let mut seen = Vec::new();
        items.sort_by_cached_key(|item| Reverse(self.depth_with(key(item), &mut seen)));
    }
}
impl<K: Eq + Hash> Extend<(K, Option<K>)> for ParentMap<K> {
    fn extend<I: IntoIterator<Item = (K, Option<K>)>>(&mut self, iter: I) {
        self.parents.extend(iter);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderPath<'a> {
    path: &'a str,
    delimiter: char,
}

impl<'a> FolderPath<'a> {
    pub fn new(path: &'a str, delimiter: char) -> FolderPath<'a> {
        FolderPath { path, delimiter }
    }

    pub fn depth(self) -> usize {
        self.path.matches(self.delimiter).count()
    }

    pub fn parent(self) -> Option<&'a str> {
        self.path
            .rsplit_once(self.delimiter)
            .map(|(parent, _)| parent)
    }

    pub fn leaf(self) -> &'a str {
        self.path
            .rsplit_once(self.delimiter)
            .map_or(self.path, |(_, leaf)| leaf)
    }

    pub fn sort_children_first(paths: &mut [String], delimiter: char) {
        FolderPath::sort_children_first_by(paths, delimiter, String::as_str);
    }

    pub fn sort_children_first_by<T>(items: &mut [T], delimiter: char, path: impl Fn(&T) -> &str) {
        items.sort_by(|a, b| {
            let (a, b) = (path(a), path(b));
            let depth_a = FolderPath::new(a, delimiter).depth();
            let depth_b = FolderPath::new(b, delimiter).depth();
            depth_b.cmp(&depth_a).then_with(|| a.cmp(b))
        });
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/tree/tests.rs"]
mod tests;
