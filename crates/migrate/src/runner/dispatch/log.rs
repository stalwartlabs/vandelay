/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use time::OffsetDateTime;
use vandelay_engine::logging::LogLevel;

use crate::flow::event::ApiEvent;
use crate::flow::ops::log::LogRecord;
use crate::jobs::AccountId;
use crate::project::slug::Slug;
use crate::runner::logs::RUNNER_LOG;

use super::Dispatcher;

const TARGET_ADDRESS: &str = "SELECT target_address FROM accounts WHERE id = ?1";
const TEXT_MAX: usize = 16 * 1024;
const TRUNCATED: &str = " ... <truncated>";

impl Dispatcher {
    pub(super) fn log(&mut self, account: Option<AccountId>, level: LogLevel, text: Box<str>) {
        let record = LogRecord {
            at: OffsetDateTime::now_utc(),
            level,
            text,
        };
        let slug = account.and_then(|id| self.log_slug(id));
        let name = slug.as_ref().map_or(RUNNER_LOG, Slug::as_str);
        if let Some(failed) = self.logs.write(name, &record) {
            self.hub.publish(|seq| ApiEvent::Log {
                seq,
                account: None,
                level: LogLevel::Warn,
                text: failed,
            });
        }
        let mut text = record.text;
        if text.len() > TEXT_MAX {
            let mut cut = text.into_string();
            cut.truncate(cut.floor_char_boundary(TEXT_MAX));
            cut.push_str(TRUNCATED);
            text = cut.into_boxed_str();
        }
        self.hub.publish(|seq| ApiEvent::Log {
            seq,
            account,
            level,
            text,
        });
    }

    fn log_slug(&self, id: AccountId) -> Option<Slug> {
        let target: Box<str> = self
            .reader
            .prepare_cached(TARGET_ADDRESS)
            .and_then(|mut select| select.query_row([id.get()], |row| row.get(0)))
            .ok()?;
        Some(Slug::of(&target))
    }
}
