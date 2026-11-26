/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod dav;
pub mod ews;
pub mod gmail;
pub mod google;
pub mod graph;
pub mod imap;
pub mod jmap;
pub mod maildir;
pub mod managesieve;
mod settings;
pub mod takeout;
pub mod zimbra;

pub use settings::{Keyed, SettingsImport, SieveScriptRow};

use crate::archive::rows::Write;
use crate::logging::Logger;
use crate::sync::cancel::Cancel;
use crate::sync::{RunOptions, RunOutcome, SummaryType, TypeCounts};

macro_rules! imports {
    ($($variant:ident($ty:ty),)+) => {
        pub enum Import {
            $($variant($ty),)+
        }

        impl Import {
            pub fn run(self, options: RunOptions) -> RunOutcome {
                let archive = options.archive.clone();
                let logger = options.logger.clone();
                let mut outcome = match self {
                    $(Import::$variant(import) => import.run(options),)+
                };
                outcome.summary.count_archived(&archive, &logger);
                outcome
            }
        }

        $(
            impl From<$ty> for Import {
                fn from(import: $ty) -> Import {
                    Import::$variant(import)
                }
            }
        )+
    };
}

imports! {
    Jmap(jmap::JmapImport),
    Imap(imap::ImapImport),
    Dav(dav::DavImport),
    LocalDav(dav::LocalDavImport),
    ManageSieve(managesieve::ManageSieveImport),
    Maildir(maildir::MaildirImport),
    Takeout(takeout::TakeoutImport),
    Zimbra(zimbra::ZimbraImport),
    Ews(ews::EwsImport),
    Graph(graph::GraphImport),
    Gmail(gmail::GmailImport),
    Google(google::GoogleImport),
    Settings(settings::SettingsImport),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enumerated {
    Complete,
    Partial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selection {
    Whole,
    Narrowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Upserted {
    Created,
    Changed,
    Unchanged,
}

impl Upserted {
    pub(crate) fn count(self, counts: &mut TypeCounts) {
        match self {
            Upserted::Created => {
                counts.created += 1;
                counts.fetched += 1;
            }
            Upserted::Changed => {
                counts.updated += 1;
                counts.fetched += 1;
            }
            Upserted::Unchanged => {}
        }
    }

    pub(crate) fn count_listed(self, counts: &mut TypeCounts) {
        match self {
            Upserted::Changed => counts.updated += 1,
            Upserted::Created | Upserted::Unchanged => self.count(counts),
        }
    }
}

impl From<Write> for Upserted {
    fn from(write: Write) -> Upserted {
        match write {
            Write::Changed => Upserted::Changed,
            Write::Unchanged => Upserted::Unchanged,
        }
    }
}

pub(crate) struct Progress {
    ty: SummaryType,
    done: u64,
    total: Option<u64>,
    bytes: u64,
    cancel: Cancel,
}

impl Progress {
    pub(crate) fn new(
        ty: impl Into<SummaryType>,
        total: Option<u64>,
        options: &RunOptions,
    ) -> Progress {
        let ty = ty.into();
        options.logger.progress_start(ty, total);
        Progress {
            ty,
            done: 0,
            total,
            bytes: 0,
            cancel: options.cancel.clone(),
        }
    }

    pub(crate) fn advance(&mut self, logger: &Logger, bytes: u64) {
        self.done += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.cancel.is_running() {
            logger.progress_count(self.ty, self.done, self.total, self.bytes);
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/import/tests.rs"]
mod tests;
