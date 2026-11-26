/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpClass {
    Success,
    Retryable,
    Auth,
    Vanished,
    Fatal,
}

const UNAUTHORIZED: u16 = 401;
const FORBIDDEN: u16 = 403;
const NOT_FOUND: u16 = 404;
const REQUEST_TIMEOUT: u16 = 408;
const GONE: u16 = 410;
const TOO_MANY_REQUESTS: u16 = 429;
const INTERNAL_SERVER_ERROR: u16 = 500;
const BAD_GATEWAY: u16 = 502;
const SERVICE_UNAVAILABLE: u16 = 503;
const GATEWAY_TIMEOUT: u16 = 504;

impl HttpClass {
    pub fn of_status(status: u16) -> HttpClass {
        match status {
            200..=299 => HttpClass::Success,
            UNAUTHORIZED | FORBIDDEN => HttpClass::Auth,
            NOT_FOUND | GONE => HttpClass::Vanished,
            TOO_MANY_REQUESTS
            | INTERNAL_SERVER_ERROR
            | BAD_GATEWAY
            | SERVICE_UNAVAILABLE
            | GATEWAY_TIMEOUT => HttpClass::Retryable,
            _ => HttpClass::Fatal,
        }
    }

    pub fn arms_throttle(status: u16) -> bool {
        matches!(status, TOO_MANY_REQUESTS | SERVICE_UNAVAILABLE)
    }

    pub fn renews_token(status: u16) -> bool {
        status == UNAUTHORIZED
    }

    pub fn is_permanent(status: u16) -> bool {
        !matches!(
            status,
            UNAUTHORIZED | REQUEST_TIMEOUT | TOO_MANY_REQUESTS | 500..=599
        )
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/graph/retry/tests.rs"]
mod tests;
