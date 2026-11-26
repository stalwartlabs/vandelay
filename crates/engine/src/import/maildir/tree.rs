/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::iter;
use std::path::{Path, PathBuf};

use regex::Regex;

use crate::imap::automap::{Automap, FolderRole};
use crate::imap::name::NameEncoding;
use crate::import::Selection;
use crate::sync::tree::FolderPath;

const INBOX: &str = "INBOX";
pub(super) const DELIMITER: char = '.';

pub(super) fn is_dir_or_error(path: &Path) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(path).is_err() => {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Presence {
    OnDisk,
    Ephemeral,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedFolder {
    pub name: String,
    pub decoded_name: String,
    pub leaf: String,
    pub parent_path: Option<String>,
    pub path: PathBuf,
    pub role: Option<FolderRole>,
    pub presence: Presence,
}

#[derive(Debug)]
pub(super) struct Discovered {
    pub folders: Vec<ResolvedFolder>,
    pub without_cur: HashSet<String>,
}

pub(super) struct FolderFilters {
    pub include: Vec<Regex>,
    pub exclude: Vec<Regex>,
    pub explicit: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DiscoverError {
    #[error("path does not exist: {0}")]
    NotFound(PathBuf),
    #[error("path is not a directory: {0}")]
    NotADirectory(PathBuf),
    #[error("not a Maildir: {0} (missing cur/ subdirectory)")]
    NotAMaildir(PathBuf),
    #[error(
        "only Maildir++ layout is supported: found directory {0:?} that looks like a non-prefixed \
         subfolder (subfolders must be named with a leading '.', e.g. '.Sent')"
    )]
    NotMaildirPlus(String),
    #[error("io error walking {0}: {1}")]
    Io(PathBuf, io::Error),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct MaildirName<'a>(pub &'a str);

impl<'a> MaildirName<'a> {
    fn folder_path(self) -> FolderPath<'a> {
        FolderPath::new(self.0, DELIMITER)
    }

    pub fn parent(self) -> Option<&'a str> {
        self.folder_path().parent()
    }

    pub fn leaf(self) -> &'a str {
        self.folder_path().leaf()
    }

    pub fn depth(self) -> usize {
        self.folder_path().depth()
    }

    pub fn ancestors_and_self(self) -> impl Iterator<Item = &'a str> {
        let name = self.0;
        name.char_indices()
            .filter(|&(_, c)| c == DELIMITER)
            .filter_map(move |(end, _)| name.get(..end))
            .chain(iter::once(name))
    }

    fn decode_segment(segment: &str) -> Cow<'_, str> {
        if !segment.contains('&') {
            return Cow::Borrowed(segment);
        }
        NameEncoding::ModifiedUtf7
            .decode(segment)
            .map_or(Cow::Borrowed(segment), Cow::Owned)
    }

    pub fn decoded(self) -> String {
        let mut decoded = String::with_capacity(self.0.len());
        for (index, segment) in self.0.split(DELIMITER).enumerate() {
            if index > 0 {
                decoded.push(DELIMITER);
            }
            decoded.push_str(&MaildirName::decode_segment(segment));
        }
        decoded
    }

    pub fn decoded_leaf(self) -> String {
        MaildirName::decode_segment(self.leaf()).into_owned()
    }
}

impl ResolvedFolder {
    fn ephemeral(name: &str, root: &Path) -> ResolvedFolder {
        let maildir = MaildirName(name);
        ResolvedFolder {
            decoded_name: maildir.decoded(),
            leaf: maildir.decoded_leaf(),
            parent_path: maildir.parent().map(str::to_owned),
            name: name.to_owned(),
            path: root.to_path_buf(),
            role: None,
            presence: Presence::Ephemeral,
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        self.presence == Presence::Ephemeral
    }

    pub fn discover(root: &Path, automap: Automap) -> Result<Discovered, DiscoverError> {
        if !root.exists() {
            return Err(DiscoverError::NotFound(root.to_path_buf()));
        }
        let meta = fs::metadata(root).map_err(|e| DiscoverError::Io(root.to_path_buf(), e))?;
        if !meta.is_dir() {
            return Err(DiscoverError::NotADirectory(root.to_path_buf()));
        }
        if !root.join("cur").is_dir() {
            return Err(DiscoverError::NotAMaildir(root.to_path_buf()));
        }
        let mut folders = vec![ResolvedFolder {
            name: INBOX.to_owned(),
            decoded_name: INBOX.to_owned(),
            leaf: INBOX.to_owned(),
            parent_path: None,
            path: root.to_path_buf(),
            role: Some(FolderRole::Source("inbox")),
            presence: Presence::OnDisk,
        }];

        let mut subfolders: Vec<(String, PathBuf)> = Vec::new();
        let mut without_cur = HashSet::new();
        let entries = fs::read_dir(root).map_err(|e| DiscoverError::Io(root.to_path_buf(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| DiscoverError::Io(root.to_path_buf(), e))?;
            let path = entry.path();
            let Some(raw_name) = path.file_name() else {
                continue;
            };
            let name = raw_name.to_string_lossy();
            if matches!(name.as_ref(), "cur" | "new" | "tmp") {
                continue;
            }
            let dotted = name.starts_with(DELIMITER);
            let has_cur = match is_dir_or_error(&path) {
                Ok(true) => is_dir_or_error(&path.join("cur")).unwrap_or(dotted),
                Ok(false) => continue,
                Err(_) => dotted,
            };
            match (name.strip_prefix(DELIMITER), has_cur) {
                (Some(""), _) | (None, false) => {}
                (Some(stripped), true) => subfolders.push((stripped.to_owned(), path)),
                (Some(stripped), false) => {
                    without_cur.insert(stripped.to_owned());
                }
                (None, true) => return Err(DiscoverError::NotMaildirPlus(name.into_owned())),
            }
        }

        subfolders.sort_by(|a, b| a.0.cmp(&b.0));

        let mut known: HashSet<String> = HashSet::with_capacity(subfolders.len() + 1);
        known.insert(INBOX.to_owned());
        folders.reserve(subfolders.len());
        for (canonical, path) in subfolders {
            let maildir = MaildirName(&canonical);
            if let Some(parent) = maildir.parent() {
                for ancestor in MaildirName(parent).ancestors_and_self() {
                    if !known.contains(ancestor) {
                        known.insert(ancestor.to_owned());
                        folders.push(ResolvedFolder::ephemeral(ancestor, root));
                    }
                }
            }
            let decoded_name = maildir.decoded();
            let role = match automap {
                Automap::Enabled => automap.classify(&decoded_name, &[], ""),
                Automap::Disabled => None,
            };
            folders.push(ResolvedFolder {
                leaf: maildir.decoded_leaf(),
                parent_path: maildir.parent().map(str::to_owned),
                name: canonical.clone(),
                decoded_name,
                path,
                role,
                presence: Presence::OnDisk,
            });
            known.insert(canonical);
        }
        Ok(Discovered {
            folders,
            without_cur,
        })
    }

    pub fn restore_ephemeral_parents(folders: &mut Vec<ResolvedFolder>, root: &Path) {
        let mut known: HashSet<&str> = folders.iter().map(|f| f.name.as_str()).collect();
        let mut missing: Vec<ResolvedFolder> = Vec::new();
        for parent in folders.iter().filter_map(|f| f.parent_path.as_deref()) {
            for ancestor in MaildirName(parent).ancestors_and_self() {
                if known.insert(ancestor) {
                    missing.push(ResolvedFolder::ephemeral(ancestor, root));
                }
            }
        }
        if missing.is_empty() {
            return;
        }
        folders.extend(missing);
        folders.sort_by_key(|f| MaildirName(&f.name).depth());
    }
}

impl FolderFilters {
    pub fn selection(&self) -> Selection {
        if self.include.is_empty() && self.exclude.is_empty() && self.explicit.is_empty() {
            Selection::Whole
        } else {
            Selection::Narrowed
        }
    }

    pub fn selects_archived(&self, name: &str) -> bool {
        self.matches(&MaildirName(name).decoded())
    }

    pub fn apply(&self, folders: Vec<ResolvedFolder>) -> Vec<ResolvedFolder> {
        folders
            .into_iter()
            .filter(|f| self.matches(&f.decoded_name))
            .collect()
    }

    fn matches(&self, name: &str) -> bool {
        if !self.explicit.is_empty() {
            return self.explicit.iter().any(|e| e == name);
        }
        if !self.include.is_empty() && !self.include.iter().any(|r| r.is_match(name)) {
            return false;
        }
        !self.exclude.iter().any(|r| r.is_match(name))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/maildir/tree/tests.rs"]
mod tests;
