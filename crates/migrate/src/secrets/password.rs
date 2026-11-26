/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use aws_lc_rs::rand;
use vandelay_engine::net::token::Secret;
use zeroize::Zeroizing;

use crate::jobs::AccountId;
use crate::project::ProjectError;

pub const ALPHABET: &[u8; 56] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const ALPHABET_LEN: u8 = 56;
const ACCEPT_BELOW: u8 = ALPHABET_LEN * 4;
const DRAW: usize = 64;

const TEMP_KEY_PREFIX: &str = "temp/";
pub const EXPORT_PASSPHRASE_MIN_CHARS: usize = 12;

pub struct TempPassword(Zeroizing<String>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempKey(Box<str>);

#[derive(Debug, Default)]
pub struct TempPasswords(HashMap<Box<str>, Secret>);

impl TempPassword {
    pub fn generate(length: u8) -> Result<TempPassword, ProjectError> {
        let length = usize::from(length);
        let mut password = Zeroizing::new(String::with_capacity(length));
        let mut draw = Zeroizing::new([0u8; DRAW]);
        while password.len() < length {
            rand::fill(draw.as_mut_slice()).map_err(|_| ProjectError::Random)?;
            let missing = length - password.len();
            password.extend(
                draw.iter()
                    .filter(|&&byte| byte < ACCEPT_BELOW)
                    .filter_map(|&byte| ALPHABET.get(usize::from(byte % ALPHABET_LEN)))
                    .map(|&symbol| char::from(symbol))
                    .take(missing),
            );
        }
        Ok(TempPassword(password))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_secret(self) -> Secret {
        Secret::from(self.0.as_str())
    }
}

impl TempKey {
    pub fn new(account: AccountId) -> TempKey {
        TempKey(format!("{TEMP_KEY_PREFIX}{account}").into_boxed_str())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TempPasswords {
    pub fn with_capacity(capacity: usize) -> TempPasswords {
        TempPasswords(HashMap::with_capacity(capacity))
    }

    pub fn get(&self, vault_key: &str) -> Option<&Secret> {
        self.0.get(vault_key)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn insert(&mut self, key: &TempKey, secret: &Secret) {
        self.0.insert(key.0.clone(), Secret::from(secret.expose()));
    }
}
