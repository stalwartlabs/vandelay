/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::VecDeque;
use std::fmt::Write;

use vandelay_migrate::flow::api::{ApiError, ApiErrorKind};
use vandelay_migrate::flow::event::OutcomeView;
use vandelay_migrate::flow::id::ActionId;
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::jobs::TaskId;

use crate::text::LOCALE;
use crate::theme::Level;

const DONE: &str = ": done";
const FAILED: &str = " failed: ";
const A_TASK: &str = "a task";
const LAST: &str = " failed; last: ";
const EARLY_CAP: usize = 32;

struct Ended {
    task: TaskId,
    error: Option<ApiError>,
}

struct Watch {
    action: ActionId,
    open: Vec<TaskId>,
    total: usize,
    failed: usize,
    stopped: bool,
}

pub struct Notice {
    pub level: Level,
    pub text: String,
}

impl Notice {
    pub fn done(action: ActionId) -> Notice {
        let mut text = String::from(action.label().text(LOCALE));
        text.push_str(DONE);
        Notice {
            level: Level::Ok,
            text,
        }
    }

    pub fn preflight(error: Option<&ApiError>) -> Option<Notice> {
        let Some(error) = error else {
            return Some(Notice::done(ActionId::Preflight));
        };
        if error.kind == ApiErrorKind::Interrupted {
            return None;
        }
        let mut text = String::from(ActionId::Preflight.label().text(LOCALE));
        text.push_str(FAILED);
        push_error(&mut text, error);
        Some(Notice {
            level: Level::Error,
            text,
        })
    }
}

#[derive(Default)]
pub struct Watching {
    watches: Vec<Watch>,
    early: VecDeque<Ended>,
}

impl Watching {
    pub fn started(&mut self, action: ActionId, tasks: &[TaskId]) -> Notice {
        let mut text = String::new();
        Msg::UiActionAccepted.append(LOCALE, &[Arg::Msg(action.label())], &mut text);
        let accepted = Notice {
            level: Level::Info,
            text,
        };
        if tasks.is_empty() {
            return accepted;
        }
        let mut open = tasks.to_vec();
        open.sort_unstable();
        open.dedup();
        let at = self.watches.len();
        self.watches.push(Watch {
            action,
            total: open.len(),
            open,
            failed: 0,
            stopped: false,
        });
        let mut notice = None;
        while let Some((pos, index)) = self.watches.get(at).and_then(|watch| {
            self.early.iter().enumerate().find_map(|(pos, ended)| {
                watch
                    .open
                    .binary_search(&ended.task)
                    .ok()
                    .map(|index| (pos, index))
            })
        }) {
            let Some(ended) = self.early.remove(pos) else {
                break;
            };
            if let Some(closed) = self.close(at, index, ended.error.as_ref()) {
                notice = Some(closed);
            }
        }
        notice.unwrap_or(accepted)
    }

    pub fn clear(&mut self) {
        self.watches.clear();
        self.early.clear();
    }

    pub fn finished(&mut self, task: TaskId, outcome: &OutcomeView) -> Option<Notice> {
        let error = outcome
            .error
            .as_ref()
            .filter(|error| error.kind != ApiErrorKind::Interrupted);
        let found = self.watches.iter().enumerate().find_map(|(at, watch)| {
            watch
                .open
                .binary_search(&task)
                .ok()
                .map(|index| (at, index))
        });
        if let Some(retry) = &outcome.retry {
            let error = error?;
            let mut text = String::new();
            self.subject(found.map(|(at, _)| at), &mut text);
            text.push_str(FAILED);
            push_error(&mut text, error);
            let _ = write!(text, "; retry {} of {}", retry.number, retry.of);
            return Some(Notice {
                level: Level::Warn,
                text,
            });
        }
        let Some((at, index)) = found else {
            if self.early.len() == EARLY_CAP {
                self.early.pop_front();
            }
            self.early.push_back(Ended {
                task,
                error: outcome.error.clone(),
            });
            let mut text = String::from(A_TASK);
            text.push_str(FAILED);
            push_error(&mut text, error?);
            return Some(Notice {
                level: Level::Error,
                text,
            });
        };
        self.close(at, index, outcome.error.as_ref())
    }

    fn close(&mut self, at: usize, index: usize, ended: Option<&ApiError>) -> Option<Notice> {
        let error = ended.filter(|error| error.kind != ApiErrorKind::Interrupted);
        let watch = self.watches.get_mut(at)?;
        watch.open.remove(index);
        if error.is_some() {
            watch.failed += 1;
        }
        watch.stopped |= error.is_none() && ended.is_some();
        let ended = watch.open.is_empty();
        if ended && watch.failed == 0 && watch.stopped {
            self.watches.remove(at);
            return None;
        }
        let mut text = String::from(watch.action.label().text(LOCALE));
        let level = match (error, watch.failed) {
            (None, 0) if ended => {
                text.push_str(DONE);
                Level::Ok
            }
            (None, _) if !ended => return None,
            (Some(error), _) if watch.total == 1 => {
                text.push_str(FAILED);
                push_error(&mut text, error);
                Level::Error
            }
            (error, failed) => {
                let _ = write!(text, ": {failed} of {}", watch.total);
                match error {
                    Some(error) => {
                        text.push_str(LAST);
                        push_error(&mut text, error);
                    }
                    None => text.push_str(" failed"),
                }
                Level::Error
            }
        };
        if ended {
            self.watches.remove(at);
        }
        Some(Notice { level, text })
    }

    fn subject(&self, at: Option<usize>, out: &mut String) {
        match at.and_then(|at| self.watches.get(at)) {
            Some(watch) => out.push_str(watch.action.label().text(LOCALE)),
            None => out.push_str(A_TASK),
        }
    }
}

fn push_error(out: &mut String, error: &ApiError) {
    error.msg.append(LOCALE, &error.args, out);
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/tui/src/app/watch/tests.rs"]
mod tests;
