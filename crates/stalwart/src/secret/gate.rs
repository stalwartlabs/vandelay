/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use encodify::base64::{Base64, Padding, STANDARD};
use phc::PasswordHash;

const STANDARD_OPTIONAL_PAD: Base64 = STANDARD.with_padding(Padding::Optional);

pub(super) fn stored_verbatim(s: &str) -> bool {
    matches!(s.as_bytes().first(), Some(b'$' | b'{')) && is_password_hash(s)
}

fn is_password_hash(s: &str) -> bool {
    if s.starts_with("$argon2") || s.starts_with("$pbkdf2") || s.starts_with("$scrypt") {
        is_complete_phc(s)
    } else if s.starts_with("$2") {
        is_bcrypt_format(s)
    } else if let Some(body) = s.strip_prefix("$1$") {
        is_md5_crypt(body)
    } else if let Some(body) = s.strip_prefix("$5$") {
        is_sha_crypt(body, SHA256_CRYPT_LEN)
    } else if let Some(body) = s.strip_prefix("$6$") {
        is_sha_crypt(body, SHA512_CRYPT_LEN)
    } else if let Some(body) = s.strip_prefix("$sha1$") {
        is_sha1_crypt(body)
    } else if s.starts_with('_') {
        is_unix_des_crypt(s)
    } else if let Some(rest) = s.strip_prefix('{') {
        rest.split_once('}')
            .is_some_and(|(scheme, body)| is_ldap_hash(scheme, body))
    } else {
        false
    }
}

pub(super) const SHA256_CRYPT_LEN: usize = 43;
pub(super) const SHA512_CRYPT_LEN: usize = 86;
const MD5_CRYPT_SALT_MAX: usize = 8;
const MD5_CRYPT_LEN: usize = 22;
const SHA_CRYPT_SALT_MAX: usize = 16;
const SHA1_CRYPT_SALT_MAX: usize = 64;
const SHA1_CRYPT_LEN: usize = 28;
const DES_CRYPT_LEN: usize = 13;
const BSDI_CRYPT_BODY_LEN: usize = 19;
const BCRYPT_BODY_LEN: usize = 53;

fn is_complete_phc(s: &str) -> bool {
    PasswordHash::new(s).is_ok_and(|h| h.hash.is_some() && h.salt.is_some())
}

fn is_crypt_b64(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'/'
}

fn all_crypt_b64(s: &[u8]) -> bool {
    !s.is_empty() && s.iter().copied().all(is_crypt_b64)
}

pub(super) fn is_bcrypt_format(s: &str) -> bool {
    let [
        b'$',
        b'2',
        variant,
        b'$',
        cost_high,
        cost_low,
        b'$',
        body @ ..,
    ] = s.as_bytes()
    else {
        return false;
    };
    matches!(variant, b'a' | b'b' | b'x' | b'y')
        && cost_high.is_ascii_digit()
        && cost_low.is_ascii_digit()
        && body.len() == BCRYPT_BODY_LEN
        && body.iter().copied().all(is_crypt_b64)
}

pub(super) fn is_md5_crypt(body: &str) -> bool {
    body.split_once('$').is_some_and(|(salt, hash)| {
        salt.len() <= MD5_CRYPT_SALT_MAX
            && all_crypt_b64(salt.as_bytes())
            && hash.len() == MD5_CRYPT_LEN
            && all_crypt_b64(hash.as_bytes())
    })
}

pub(super) fn is_sha_crypt(body: &str, hash_len: usize) -> bool {
    let remainder = match body.strip_prefix("rounds=") {
        Some(after) => match after.split_once('$') {
            Some((rounds, rest))
                if !rounds.is_empty() && rounds.bytes().all(|b| b.is_ascii_digit()) =>
            {
                rest
            }
            _ => return false,
        },
        None => body,
    };
    remainder.split_once('$').is_some_and(|(salt, hash)| {
        salt.len() <= SHA_CRYPT_SALT_MAX
            && all_crypt_b64(salt.as_bytes())
            && hash.len() == hash_len
            && all_crypt_b64(hash.as_bytes())
    })
}

pub(super) fn is_sha1_crypt(body: &str) -> bool {
    let mut parts = body.splitn(3, '$');
    let (Some(rounds), Some(salt), Some(hash)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !rounds.is_empty()
        && rounds.bytes().all(|b| b.is_ascii_digit())
        && salt.len() <= SHA1_CRYPT_SALT_MAX
        && all_crypt_b64(salt.as_bytes())
        && hash.len() == SHA1_CRYPT_LEN
        && all_crypt_b64(hash.as_bytes())
}

fn is_ldap_hash(scheme: &str, body: &str) -> bool {
    hashify::fnc_map_ignore_case!(scheme.as_bytes(),
        "SHA" => b64_decoded_len_eq(body, 20),
        "SSHA" => b64_decoded_len_ge(body, 21),
        "SHA256" => b64_decoded_len_eq(body, 32),
        "SSHA256" => b64_decoded_len_ge(body, 33),
        "SHA512" => b64_decoded_len_eq(body, 64),
        "SSHA512" => b64_decoded_len_ge(body, 65),
        "MD5" => b64_decoded_len_eq(body, 16),
        "ARGON2" => is_complete_phc(body),
        "ARGON2I" => is_complete_phc(body),
        "ARGON2ID" => is_complete_phc(body),
        "PBKDF2" => is_complete_phc(body),
        "CRYPT" => is_password_hash(body) || is_unix_des_crypt(body),
        _ => false
    )
}

pub(super) fn is_des_crypt(s: &str) -> bool {
    s.len() == DES_CRYPT_LEN && s.bytes().all(is_crypt_b64)
}

fn is_unix_des_crypt(s: &str) -> bool {
    is_des_crypt(s) || is_bsdi_crypt(s)
}

pub(super) fn is_bsdi_crypt(s: &str) -> bool {
    s.strip_prefix('_')
        .is_some_and(|body| body.len() == BSDI_CRYPT_BODY_LEN && body.bytes().all(is_crypt_b64))
}

fn b64_decoded_len_eq(body: &str, len: usize) -> bool {
    STANDARD_OPTIONAL_PAD.decoded_len(body) == Ok(len)
}

fn b64_decoded_len_ge(body: &str, min: usize) -> bool {
    STANDARD_OPTIONAL_PAD
        .decoded_len(body)
        .is_ok_and(|len| len >= min)
}

pub(super) fn b64_decode(body: &str) -> Option<Vec<u8>> {
    STANDARD_OPTIONAL_PAD.decode(body).ok()
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/secret/gate/tests.rs"]
mod tests;
