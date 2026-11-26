/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::time::{Duration, Instant};

use vandelay_engine::types::ObjectType;
use vandelay_migrate::flow::api::{AccountRef, Request};
use vandelay_migrate::flow::table::PageRef;
use vandelay_migrate::flow::wire::ObjectKey;
use vandelay_migrate::jobs::AccountId;

pub const PAGE: u16 = 100;
pub const BUSY_RETRY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub account: AccountId,
    pub target: Option<ObjectType>,
    pub page: PageRef,
}

impl Ask {
    pub fn request(self) -> Request {
        Request::Inspect {
            account: AccountRef::Id(self.account),
            target: self.target.map(ObjectKey),
            page: self.page,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fetch {
    Due(Option<Instant>),
    Sent(Ask),
    Shown,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Body {
    Waiting,
    Busy,
    Text { text: Box<str>, rows: usize },
    Failed(Box<str>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Busy,
    NoRunner,
    Lost(Box<str>),
    Final(Box<str>),
}

pub struct Preview {
    account: AccountId,
    target: Option<ObjectType>,
    offset: u64,
    fetch: Fetch,
    body: Body,
    scroll: usize,
    lost: bool,
}

impl Preview {
    pub fn new(account: AccountId) -> Preview {
        Preview {
            account,
            target: None,
            offset: 0,
            fetch: Fetch::Due(None),
            body: Body::Waiting,
            scroll: 0,
            lost: false,
        }
    }

    pub fn account(&self) -> AccountId {
        self.account
    }

    pub fn target(&self) -> Option<ObjectType> {
        self.target
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn body(&self) -> &Body {
        &self.body
    }

    pub fn is_paged(&self) -> bool {
        self.target
            .is_some_and(|ty| !matches!(ty, ObjectType::Mailbox | ObjectType::FileNode))
    }

    fn ask(&self) -> Ask {
        Ask {
            account: self.account,
            target: self.target,
            page: PageRef {
                offset: self.offset,
                size: PAGE,
            },
        }
    }

    pub fn poll(&mut self, now: Instant) -> Option<Ask> {
        match self.fetch {
            Fetch::Due(Some(at)) if at > now => None,
            Fetch::Due(_) => {
                let ask = self.ask();
                self.fetch = Fetch::Sent(ask);
                Some(ask)
            }
            Fetch::Sent(_) | Fetch::Shown => None,
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        match self.fetch {
            Fetch::Due(at) => at,
            Fetch::Sent(_) | Fetch::Shown => None,
        }
    }

    fn answers(&mut self) -> bool {
        match self.fetch {
            Fetch::Sent(ask) if ask == self.ask() => true,
            Fetch::Sent(_) => {
                self.fetch = Fetch::Due(None);
                false
            }
            Fetch::Due(_) | Fetch::Shown => false,
        }
    }

    pub fn apply(&mut self, text: Box<str>) -> bool {
        if !self.answers() {
            return false;
        }
        let rows = text.lines().count();
        self.body = Body::Text { text, rows };
        self.fetch = Fetch::Shown;
        self.scroll = 0;
        true
    }

    pub fn failed(&mut self, failure: Failure, now: Instant) -> bool {
        if !self.answers() {
            return false;
        }
        let retry = Fetch::Due(Some(now + BUSY_RETRY));
        (self.body, self.fetch) = match failure {
            Failure::Busy => (Body::Busy, retry),
            Failure::NoRunner => (Body::Waiting, retry),
            Failure::Lost(error) if !self.lost => {
                self.lost = true;
                (Body::Failed(error), retry)
            }
            Failure::Lost(error) | Failure::Final(error) => (Body::Failed(error), Fetch::Shown),
        };
        true
    }

    pub fn next_view(&mut self) {
        let next = match self.target {
            None => ObjectType::ALL.first().copied(),
            Some(ty) => ObjectType::ALL.get(ty.index() + 1).copied(),
        };
        self.show(next, 0);
    }

    pub fn previous_view(&mut self) {
        let previous = match self.target {
            None => ObjectType::ALL.last().copied(),
            Some(ty) => ty
                .index()
                .checked_sub(1)
                .and_then(|at| ObjectType::ALL.get(at))
                .copied(),
        };
        self.show(previous, 0);
    }

    pub fn next_page(&mut self) {
        if self.is_paged() {
            self.show(self.target, self.offset.saturating_add(u64::from(PAGE)));
        }
    }

    pub fn previous_page(&mut self) {
        if self.is_paged() && self.offset > 0 {
            self.show(self.target, self.offset.saturating_sub(u64::from(PAGE)));
        }
    }

    fn show(&mut self, target: Option<ObjectType>, offset: u64) {
        self.target = target;
        self.offset = offset;
        self.body = Body::Waiting;
        self.scroll = 0;
        self.lost = false;
        if !matches!(self.fetch, Fetch::Sent(_)) {
            self.fetch = Fetch::Due(None);
        }
    }

    pub fn scroll_by(&mut self, delta: isize, height: usize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.rows().saturating_sub(height));
    }

    pub fn top(&self, height: usize) -> usize {
        self.scroll.min(self.rows().saturating_sub(height))
    }

    fn rows(&self) -> usize {
        match self.body {
            Body::Text { rows, .. } => rows,
            Body::Waiting | Body::Busy | Body::Failed(_) => 0,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/ops/preview/tests.rs"]
mod tests;
