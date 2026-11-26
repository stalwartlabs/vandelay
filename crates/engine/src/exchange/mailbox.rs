/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

const ARCHIVE_SUFFIX: &str = "#archive";
const PUBLIC_FOLDERS_LOCAL: &str = "__public_folders__@";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxKind {
    Primary,
    Archive,
    PublicFolders,
}

impl MailboxKind {
    pub fn parse(value: &str) -> Option<MailboxKind> {
        hashify::map!(
            value.as_bytes(),
            MailboxKind,
            "primary" => MailboxKind::Primary,
            "archive" => MailboxKind::Archive,
            "public-folders" => MailboxKind::PublicFolders,
        )
        .copied()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MailboxKind::Primary => "primary",
            MailboxKind::Archive => "archive",
            MailboxKind::PublicFolders => "public-folders",
        }
    }

    pub fn account_id(self, owner: &str) -> SyntheticAccountId<'_> {
        SyntheticAccountId { owner, kind: self }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SyntheticAccountId<'a> {
    owner: &'a str,
    kind: MailboxKind,
}

impl fmt::Display for SyntheticAccountId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            MailboxKind::Primary => f.write_str(self.owner),
            MailboxKind::Archive => {
                f.write_str(self.owner)?;
                f.write_str(ARCHIVE_SUFFIX)
            }
            MailboxKind::PublicFolders => {
                f.write_str(PUBLIC_FOLDERS_LOCAL)?;
                f.write_str(self.owner.split('@').nth(1).unwrap_or_default())
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/exchange/mailbox/tests.rs"]
mod tests;
