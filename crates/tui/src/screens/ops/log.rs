/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::VecDeque;
use std::fmt::Write;
use std::mem;
use std::time::{Duration, Instant};

use vandelay_engine::logging::LogLevel;
use vandelay_migrate::flow::api::{ApiErrorKind, LogLine};
use vandelay_migrate::flow::event::ApiEvent;
use vandelay_migrate::flow::table::MAX_PAGE_SIZE;
use vandelay_migrate::jobs::AccountId;

use crate::text::LOCALE;

pub const POLL: Duration = Duration::from_secs(1);
pub const IDLE_POLL: Duration = Duration::from_secs(5);
pub const RETRY: Duration = Duration::from_secs(10);
pub const KEEP: usize = 2000;
pub const FEED_KEEP: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Poll {
    Due(Option<Instant>),
    Sent { after: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Appended,
    Reset,
    Ignored,
}

pub struct Follow {
    account: AccountId,
    after: u64,
    lines: VecDeque<LogLine>,
    poll: Poll,
    interval: Duration,
    scroll: Option<usize>,
    error: Option<Box<str>>,
    flashed: bool,
}

impl Follow {
    pub fn new(account: AccountId) -> Follow {
        Follow {
            account,
            after: 0,
            lines: VecDeque::new(),
            poll: Poll::Due(None),
            interval: POLL,
            scroll: None,
            error: None,
            flashed: false,
        }
    }

    pub fn account(&self) -> AccountId {
        self.account
    }

    pub fn after(&self) -> u64 {
        self.after
    }

    pub fn lines(&self) -> &VecDeque<LogLine> {
        &self.lines
    }

    pub fn is_following(&self) -> bool {
        self.scroll.is_none()
    }

    pub fn scroll(&self) -> Option<usize> {
        self.scroll
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn poll(&mut self, now: Instant) -> Option<(AccountId, u64)> {
        let due = match self.poll {
            Poll::Due(None) => true,
            Poll::Due(Some(at)) => at <= now,
            Poll::Sent { .. } => false,
        };
        if !due {
            return None;
        }
        self.poll = Poll::Sent { after: self.after };
        Some((self.account, self.after))
    }

    pub fn deadline(&self) -> Option<Instant> {
        match self.poll {
            Poll::Due(at) => at,
            Poll::Sent { .. } => None,
        }
    }

    pub fn apply(&mut self, lines: Vec<LogLine>, next: u64, now: Instant) -> Applied {
        let Poll::Sent { after, .. } = self.poll else {
            return Applied::Ignored;
        };
        let reset = next < after || lines.first().is_some_and(|line| line.seq <= after);
        if reset {
            self.lines.clear();
            self.scroll = None;
        }
        let full = lines.len() >= usize::from(MAX_PAGE_SIZE);
        self.interval = if lines.is_empty() {
            self.interval.saturating_mul(2).min(IDLE_POLL)
        } else {
            POLL
        };
        self.error = None;
        self.lines.extend(lines);
        let excess = self.lines.len().saturating_sub(KEEP);
        self.lines.drain(..excess);
        if let Some(scroll) = &mut self.scroll {
            *scroll = scroll.saturating_sub(excess);
        }
        self.after = next;
        self.poll = Poll::Due(Some(if full { now } else { now + self.interval }));
        if reset {
            Applied::Reset
        } else {
            Applied::Appended
        }
    }

    pub fn failed(&mut self, error: Box<str>, now: Instant) -> Option<&str> {
        if !matches!(self.poll, Poll::Sent { .. }) {
            return None;
        }
        self.poll = Poll::Due(Some(now + RETRY));
        let first = !mem::replace(&mut self.flashed, true);
        let error = self.error.insert(error);
        first.then_some(&**error)
    }

    pub fn toggle(&mut self, height: usize) {
        self.scroll = match self.scroll {
            Some(_) => None,
            None => Some(self.lines.len().saturating_sub(height)),
        };
    }

    pub fn scroll_by(&mut self, delta: isize, height: usize) {
        let max = self.lines.len().saturating_sub(height);
        let top = self.scroll.unwrap_or(max);
        let next = top.saturating_add_signed(delta).min(max);
        self.scroll = Some(next);
    }

    pub fn top(&self, height: usize) -> usize {
        let max = self.lines.len().saturating_sub(height);
        self.scroll.map_or(max, |scroll| scroll.min(max))
    }
}

pub struct FeedLine {
    pub account: Option<AccountId>,
    pub level: LogLevel,
    pub text: Box<str>,
}

#[derive(Default)]
pub struct Feed {
    lines: VecDeque<FeedLine>,
}

impl Feed {
    pub fn push(&mut self, event: &ApiEvent) -> bool {
        let line = match event {
            ApiEvent::Log {
                account,
                level: level @ (LogLevel::Warn | LogLevel::Error),
                text,
                ..
            } => FeedLine {
                account: *account,
                level: *level,
                text: text.clone(),
            },
            ApiEvent::Finished {
                id, task, outcome, ..
            } => {
                let Some(error) = outcome
                    .error
                    .as_ref()
                    .filter(|error| error.kind != ApiErrorKind::Interrupted)
                else {
                    return false;
                };
                let mut text = String::new();
                let _ = write!(text, "task {task} failed: ");
                error.msg.append(LOCALE, &error.args, &mut text);
                let level = match &outcome.retry {
                    Some(retry) => {
                        let _ = write!(text, "; retry {} of {}", retry.number, retry.of);
                        LogLevel::Warn
                    }
                    None => LogLevel::Error,
                };
                FeedLine {
                    account: *id,
                    level,
                    text: text.into_boxed_str(),
                }
            }
            _ => return false,
        };
        if self.lines.len() == FEED_KEEP {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
        true
    }

    pub fn lines(&self) -> &VecDeque<FeedLine> {
        &self.lines
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/ops/log/tests.rs"]
mod tests;
