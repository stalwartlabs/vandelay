/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use encodify::hex::decode_pair;
use memchr::memchr_iter;
use vandelay_stalwart::provision::desired::EmailAddress;
use zeroize::Zeroizing;

use crate::model::RawHash;

pub const HASH_QUERY: &str = "SELECT hex(email), hex(password) FROM users";
pub const USERS_DB: &str = "mail/users.sqlite";
pub const DKIM_KEY: &str = "mail/dkim/mail.private";
pub const DKIM_SELECTOR: &str = "mail";
pub const NEXTCLOUD_DB: &str = "owncloud/owncloud.db";
pub const NEXTCLOUD_QUERY: &str = "SELECT hex(uid) FROM oc_users_external";
const SEPARATOR: u8 = b'|';

#[derive(Debug, thiserror::Error)]
pub enum MiabError {
    #[error("users.sqlite row {row}: not a hex(email)|hex(password) row with a valid address")]
    HashRow { row: usize },
    #[error("owncloud.db oc_users_external row {row}: not a hex(uid) row")]
    NextcloudRow { row: usize },
    #[error(
        "Nextcloud sign-in check as {user}: {reason}; fix the master password passdb that Nextcloud signs in through, or remove nextcloud from the plan"
    )]
    NextcloudRefused { user: Box<str>, reason: Box<str> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextcloudAccount<'a> {
    Absent,
    Exact,
    CaseDiffers(&'a str),
}

#[derive(Debug, Default)]
pub struct NextcloudUsers(Vec<(Box<str>, Box<str>)>);

impl NextcloudUsers {
    pub fn parse(output: &[u8]) -> Result<NextcloudUsers, MiabError> {
        let mut users = Vec::with_capacity(memchr_iter(b'\n', output).count());
        let mut uid = Vec::new();
        for (index, line) in output.split(|byte| *byte == b'\n').enumerate() {
            let line = line.trim_ascii_end();
            if line.is_empty() {
                continue;
            }
            let invalid = || MiabError::NextcloudRow { row: index + 1 };
            unhex(line, &mut uid).ok_or_else(invalid)?;
            let uid = str::from_utf8(&uid).map_err(|_| invalid())?;
            users.push((uid.to_ascii_lowercase().into(), uid.into()));
        }
        users.sort_unstable();
        Ok(NextcloudUsers(users))
    }

    pub fn account(&self, address: &EmailAddress) -> NextcloudAccount<'_> {
        let key = address.as_str();
        let start = self.0.partition_point(|(folded, _)| folded.as_ref() < key);
        let mut matches = self
            .0
            .get(start..)
            .unwrap_or_default()
            .iter()
            .take_while(|(folded, _)| folded.as_ref() == key);
        let Some((_, first)) = matches.next() else {
            return NextcloudAccount::Absent;
        };
        if first.as_ref() == key || matches.any(|(_, uid)| uid.as_ref() == key) {
            NextcloudAccount::Exact
        } else {
            NextcloudAccount::CaseDiffers(first)
        }
    }

    pub fn addresses(&self) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .filter(|(folded, uid)| folded == uid && uid.contains('@'))
            .map(|(_, uid)| uid.as_ref())
    }
}

#[derive(Debug, Default)]
pub struct Hashes(Vec<(EmailAddress, RawHash)>);

fn unhex(hex: &[u8], out: &mut Vec<u8>) -> Option<()> {
    let (pairs, []) = hex.as_chunks::<2>() else {
        return None;
    };
    out.clear();
    out.reserve(pairs.len());
    for [high, low] in pairs {
        out.push(decode_pair(*high, *low)?);
    }
    Some(())
}

impl Hashes {
    pub fn from_rows(mut rows: Vec<(EmailAddress, RawHash)>) -> Hashes {
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Hashes(rows)
    }

    pub fn parse(output: &[u8]) -> Result<Hashes, MiabError> {
        let mut rows = Vec::with_capacity(memchr_iter(b'\n', output).count());
        let mut email = Vec::new();
        let mut password = Zeroizing::new(Vec::new());
        for (index, line) in output.split(|byte| *byte == b'\n').enumerate() {
            let line = line.trim_ascii_end();
            if line.is_empty() {
                continue;
            }
            let invalid = || MiabError::HashRow { row: index + 1 };
            let mut fields = line.split(|byte| *byte == SEPARATOR);
            let (Some(hex_email), Some(hex_password), None) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(invalid());
            };
            unhex(hex_email, &mut email).ok_or_else(invalid)?;
            unhex(hex_password, &mut password).ok_or_else(invalid)?;
            let address = str::from_utf8(&email)
                .ok()
                .and_then(|text| EmailAddress::parse(text).ok())
                .ok_or_else(invalid)?;
            if !password.is_empty() {
                rows.push((address, RawHash::new(&password)));
            }
        }
        Ok(Hashes::from_rows(rows))
    }

    pub fn get(&self, address: &EmailAddress) -> Option<&RawHash> {
        self.0
            .binary_search_by(|(key, _)| key.cmp(address))
            .ok()
            .and_then(|index| self.0.get(index))
            .map(|(_, hash)| hash)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/mailinabox/store/tests.rs"]
mod tests;
