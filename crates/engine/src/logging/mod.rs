/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::time::Duration;

mod event;
mod logo;
mod stderr;
mod style;
mod table;
mod units;
mod wire;

pub use event::{AuthPrompt, EVENT_CAPACITY, Event, EventTx, LogLevel, Phase, RunTag};
pub use logo::Logo;
pub use style::{Console, Counted, Initial, Paint, Severity, Styled, Tone};
pub use table::{Align, Column, Table};
pub use units::{ByteSize, Grouped};
pub use wire::{BodyTrace, HttpCall, TRACE_BODY_CAP, WireBody, WireCommand};

use crate::sync::{SummaryType, TypeCounts};
use wire::{Bodies, Rendered, Trace};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Quiet,
    Default,
    Progress,
    Method,
    Bodies,
}

const LEVELS: [Level; 5] = [
    Level::Quiet,
    Level::Default,
    Level::Progress,
    Level::Method,
    Level::Bodies,
];

impl Level {
    pub fn from_index(index: u8) -> Level {
        LEVELS
            .get(usize::from(index))
            .copied()
            .unwrap_or(Level::Bodies)
    }

    pub fn index(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verbosity {
    Quiet,
    Verbose(u8),
}

#[derive(Debug, Clone)]
pub enum Sink {
    Stderr(Styled),
    Channel(EventTx),
    Discard,
}

#[derive(Debug, Clone)]
pub struct Logger {
    level: Level,
    sink: Sink,
}

impl Logger {
    pub fn new(level: Level) -> Self {
        Logger {
            level,
            sink: Sink::Stderr(Styled::Plain),
        }
    }

    pub fn with_sink(self, sink: Sink) -> Self {
        Logger { sink, ..self }
    }

    pub fn sink(&self) -> &Sink {
        &self.sink
    }

    pub fn from_verbosity(verbosity: Verbosity) -> Self {
        match verbosity {
            Verbosity::Quiet => Logger::new(Level::Quiet),
            Verbosity::Verbose(extra) => Logger::new(Level::from_index(
                Level::Default.index().saturating_add(extra),
            )),
        }
    }

    pub fn level(&self) -> Level {
        self.level
    }

    pub fn enabled(&self, level: Level) -> bool {
        self.level >= level
    }

    pub fn info(&self, args: fmt::Arguments<'_>) {
        if self.enabled(Level::Default) {
            self.emit(LogLevel::Info, args);
        }
    }

    pub fn progress(&self, args: fmt::Arguments<'_>) {
        if self.enabled(Level::Progress) {
            self.emit(LogLevel::Progress, args);
        }
    }

    pub fn note(&self, args: fmt::Arguments<'_>) {
        if self.enabled(Level::Default) {
            self.emit(LogLevel::Note, args);
        }
    }

    pub fn notice(&self, args: fmt::Arguments<'_>) {
        self.emit(LogLevel::Notice, args);
    }

    pub fn warn(&self, args: fmt::Arguments<'_>) {
        self.emit(LogLevel::Warn, args);
    }

    pub fn error(&self, args: fmt::Arguments<'_>) {
        self.emit(LogLevel::Error, args);
    }

    pub fn trace_http(&self, call: &HttpCall<'_>) {
        self.trace_http_as(call, BodyTrace::Show);
    }

    pub fn trace_http_as(&self, call: &HttpCall<'_>, body_trace: BodyTrace) {
        if self.enabled(Level::Method) {
            let bodies = match (self.enabled(Level::Bodies), body_trace) {
                (false, _) => Bodies::Omit,
                (true, BodyTrace::Show) => Bodies::Show,
                (true, BodyTrace::Redact) => Bodies::Redact,
            };
            self.trace(&Trace::Http { call, bodies });
        }
    }

    pub fn trace_cmd(&self, proto: &str, command: &str, status: &str, elapsed: Duration) {
        if self.enabled(Level::Method) {
            self.trace(&Trace::Cmd {
                proto,
                command,
                status,
                elapsed,
            });
        }
    }

    pub fn trace_http_error(
        &self,
        proto: &str,
        method: &str,
        url: &str,
        error: &str,
        elapsed: Duration,
    ) {
        if self.enabled(Level::Method) {
            self.trace(&Trace::HttpError {
                proto,
                method,
                url,
                error,
                elapsed,
            });
        }
    }

    pub fn phase(&self, ty: SummaryType, phase: Phase) {
        if let Sink::Channel(tx) = &self.sink {
            tx.send(Event::Phase {
                tag: tx.tag(),
                ty,
                phase,
            });
        }
    }

    pub fn progress_count(&self, ty: SummaryType, done: u64, total: Option<u64>, bytes: u64) {
        if let Sink::Channel(tx) = &self.sink {
            tx.progress(ty, done, total, bytes);
        }
    }

    pub fn progress_start(&self, ty: SummaryType, total: Option<u64>) {
        if let Sink::Channel(tx) = &self.sink {
            tx.progress_start(ty, total);
        }
    }

    pub fn progress_add(&self, ty: SummaryType, items: u64, bytes: u64) {
        if let Sink::Channel(tx) = &self.sink {
            tx.progress_add(ty, items, bytes);
        }
    }

    pub fn has_channel(&self) -> bool {
        matches!(self.sink, Sink::Channel(_))
    }

    pub fn throttled(&self, host: &str, wait: Duration) {
        if let Sink::Channel(tx) = &self.sink {
            tx.throttled(host, wait);
        }
    }

    pub fn counts(&self, ty: SummaryType, counts: &TypeCounts) {
        if let Sink::Channel(tx) = &self.sink {
            tx.send(Event::Counts {
                tag: tx.tag(),
                ty,
                counts: Box::new(counts.clone()),
            });
        }
    }

    pub fn prompt(&self, prompt: AuthPrompt) {
        match &self.sink {
            Sink::Stderr(_) => stderr::block(&prompt),
            Sink::Channel(tx) => tx.send(Event::Prompt {
                tag: tx.tag(),
                prompt: Box::new(prompt),
            }),
            Sink::Discard => {}
        }
    }

    pub fn prompt_done(&self) {
        if let Sink::Channel(tx) = &self.sink {
            tx.send(Event::PromptDone { tag: tx.tag() });
        }
    }

    fn emit(&self, level: LogLevel, args: fmt::Arguments<'_>) {
        match &self.sink {
            Sink::Stderr(styled) => stderr::line(*styled, level, args),
            Sink::Channel(tx) => tx.log(level, args.to_string().into_boxed_str()),
            Sink::Discard => {}
        }
    }

    fn trace(&self, trace: &Trace<'_>) {
        match &self.sink {
            Sink::Stderr(styled) => stderr::block(Rendered {
                trace,
                styled: *styled,
            }),
            Sink::Channel(tx) => tx.log(
                LogLevel::Wire,
                Rendered {
                    trace,
                    styled: Styled::Plain,
                }
                .to_string()
                .into_boxed_str(),
            ),
            Sink::Discard => {}
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/logging/tests.rs"]
mod tests;
