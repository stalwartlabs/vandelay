/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::{Mutex, PoisonError};

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::rand;
use encodify::base32::STANDARD_NO_PAD;
use zeroize::Zeroizing;

use crate::error::WebError;

pub const SECRET_LEN: usize = 32;
const MAX_TOKEN_INPUT: usize = 128;

pub fn random() -> Result<Zeroizing<[u8; SECRET_LEN]>, WebError> {
    let mut bytes = Zeroizing::new([0u8; SECRET_LEN]);
    rand::fill(bytes.as_mut_slice()).map_err(|_| WebError::Random)?;
    Ok(bytes)
}

pub fn encode(bytes: &[u8]) -> Zeroizing<String> {
    Zeroizing::new(STANDARD_NO_PAD.encode(bytes))
}

pub fn same(a: &[u8], b: &[u8]) -> bool {
    verify_slices_are_equal(a, b).is_ok()
}

#[derive(Debug)]
pub struct OneTimeToken {
    hash: Mutex<Option<blake3::Hash>>,
}

impl OneTimeToken {
    pub fn generate() -> Result<(OneTimeToken, Zeroizing<String>), WebError> {
        let text = encode(random()?.as_slice());
        let token = OneTimeToken {
            hash: Mutex::new(Some(blake3::hash(text.as_bytes()))),
        };
        Ok((token, text))
    }

    pub fn consume(&self, input: &str) -> bool {
        let input = input.trim();
        if input.is_empty() || input.len() > MAX_TOKEN_INPUT {
            return false;
        }
        let normalized = Zeroizing::new(input.to_ascii_uppercase());
        let offered = blake3::hash(normalized.as_bytes());
        let mut hash = self.hash.lock().unwrap_or_else(PoisonError::into_inner);
        match *hash {
            Some(expected) if expected == offered => {
                *hash = None;
                true
            }
            _ => false,
        }
    }

    pub fn retire(&self) {
        *self.hash.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/web/src/auth/tests.rs"]
mod tests;
