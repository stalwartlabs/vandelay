/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::str::FromStr;

use serde::de::{Error, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::msg::Arg;

const TOKEN_DIGITS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Confirmation {
    pub count: u32,
    pub set: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfirmationError {
    #[error("a bare count is not a confirmation")]
    BareCount,
    #[error("expected <count>:<8 hex digits>")]
    Malformed,
}

impl Confirmation {
    pub fn token(self) -> String {
        format!("{:08x}", self.set)
    }

    pub fn token_arg(self) -> Arg {
        Arg::Text(self.token().into_boxed_str())
    }

    pub fn from_parts(count: &str, token: &str) -> Option<Confirmation> {
        Some(Confirmation {
            count: parse_digits(count)?,
            set: parse_set(token)?,
        })
    }

    pub fn from_args(count: &Arg, token: &Arg) -> Option<Confirmation> {
        let (Arg::Count(count), Arg::Text(token)) = (count, token) else {
            return None;
        };
        Some(Confirmation {
            count: u32::try_from(*count).ok()?,
            set: parse_set(token)?,
        })
    }
}

fn parse_digits(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn parse_set(text: &str) -> Option<u32> {
    if text.len() != TOKEN_DIGITS || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(text, 16).ok()
}

impl fmt::Display for Confirmation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{:08x}", self.count, self.set)
    }
}

impl FromStr for Confirmation {
    type Err = ConfirmationError;

    fn from_str(text: &str) -> Result<Confirmation, ConfirmationError> {
        let Some((count, set)) = text.split_once(':') else {
            return Err(match parse_digits(text) {
                Some(_) => ConfirmationError::BareCount,
                None => ConfirmationError::Malformed,
            });
        };
        match (parse_digits(count), parse_set(set)) {
            (Some(count), Some(set)) => Ok(Confirmation { count, set }),
            _ => Err(ConfirmationError::Malformed),
        }
    }
}

impl Serialize for Confirmation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Confirmation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Confirmation, D::Error> {
        struct ConfirmationVisitor;

        impl Visitor<'_> for ConfirmationVisitor {
            type Value = Confirmation;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a confirmation <count>:<8 hex digits>")
            }

            fn visit_str<E: Error>(self, text: &str) -> Result<Confirmation, E> {
                text.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(ConfirmationVisitor)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/confirmation/tests.rs"]
mod tests;
