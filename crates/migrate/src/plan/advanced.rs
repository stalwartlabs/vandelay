/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};
use vandelay_engine::logging::Level;

use super::value::{Span, keyword_enum, nonzero, string_serde};

const THREADS_DEFAULT: NonZeroU16 = nonzero(8);
const RUNNER_IDLE_DEFAULT: Span = Span::from_secs(600);
pub const RUNNER_IDLE_MIN: Span = Span::from_secs(10);
pub const THREADS_MAX: u16 = 256;
const MAX_RETRIES_DEFAULT: u32 = 5;

string_serde!(LogLevel);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Advanced {
    #[serde(default = "threads_default")]
    pub threads: NonZeroU16,
    #[serde(default = "runner_idle_default")]
    pub runner_idle: Span,
    #[serde(default = "max_retries_default")]
    pub max_retries: u32,
    #[serde(default)]
    pub log_level: LogLevel,
    #[serde(default)]
    pub rediscover: bool,
}

const fn threads_default() -> NonZeroU16 {
    THREADS_DEFAULT
}

const fn runner_idle_default() -> Span {
    RUNNER_IDLE_DEFAULT
}

const fn max_retries_default() -> u32 {
    MAX_RETRIES_DEFAULT
}

impl Default for Advanced {
    fn default() -> Advanced {
        Advanced {
            threads: THREADS_DEFAULT,
            runner_idle: RUNNER_IDLE_DEFAULT,
            max_retries: MAX_RETRIES_DEFAULT,
            log_level: LogLevel::default(),
            rediscover: false,
        }
    }
}

keyword_enum!(LogLevel, LogLevel, default Normal,
    Normal => "normal",
    Verbose => "verbose",
    Protocol => "protocol",
    Wire => "wire",
);

impl LogLevel {
    pub const fn engine(self) -> Level {
        match self {
            LogLevel::Normal => Level::Default,
            LogLevel::Verbose => Level::Progress,
            LogLevel::Protocol => Level::Method,
            LogLevel::Wire => Level::Bodies,
        }
    }
}
