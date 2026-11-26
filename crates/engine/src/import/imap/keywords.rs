/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::sync::keywords::{Keywords, SystemKeyword};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletedMessages {
    Skip,
    Keep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagAction {
    Keep(&'static str),
    Drop,
    Verbatim,
    Deleted,
}

impl FlagAction {
    pub fn of(flag: &str) -> FlagAction {
        let Some(system) = flag.strip_prefix('\\') else {
            return FlagAction::Verbatim;
        };
        hashify::map_ignore_case!(system.as_bytes(), FlagAction,
            "seen" => FlagAction::Keep("$seen"),
            "flagged" => FlagAction::Keep("$flagged"),
            "answered" => FlagAction::Keep("$answered"),
            "draft" => FlagAction::Keep("$draft"),
            "recent" => FlagAction::Drop,
            "deleted" => FlagAction::Deleted,
        )
        .copied()
        .unwrap_or(FlagAction::Verbatim)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Translation {
    pub keywords: Keywords,
    pub has_deleted_flag: bool,
}

impl Translation {
    pub fn from_flags(imap_flags: &[String], deleted: DeletedMessages) -> Translation {
        let mut out = Translation {
            keywords: Keywords::with_capacity(imap_flags.len()),
            has_deleted_flag: false,
        };
        for f in imap_flags {
            if f.is_empty() {
                continue;
            }
            match FlagAction::of(f) {
                FlagAction::Keep(k) => out.keywords.push(k),
                FlagAction::Drop => {}
                FlagAction::Verbatim => out.keywords.push(f),
                FlagAction::Deleted => {
                    out.has_deleted_flag = true;
                    if deleted == DeletedMessages::Keep {
                        out.keywords.push_system(SystemKeyword::Deleted);
                    }
                }
            }
        }
        out
    }

    pub fn skips(&self, deleted: DeletedMessages) -> bool {
        self.has_deleted_flag && deleted == DeletedMessages::Skip
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/imap/keywords/tests.rs"]
mod tests;
