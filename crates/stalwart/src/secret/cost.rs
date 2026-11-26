/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ops::RangeInclusive;

use phc::PasswordHash;

use super::{HashRefusal, HashScheme};

pub(super) const MAX_VALUE_LEN: usize = 1024;

const SHA_CRYPT_ROUNDS: RangeInclusive<u32> = 1000..=999_999_999;
const SHA_CRYPT_MAX_ROUNDS: u32 = 1_000_000;
const SHA1_CRYPT_ROUNDS: RangeInclusive<u32> = 1..=u32::MAX;
const SHA1_CRYPT_MAX_ROUNDS: u32 = 1_000_000;
const BCRYPT_COSTS: RangeInclusive<u32> = 4..=31;
const BCRYPT_MAX_COST: u32 = 15;

const ARGON2_DEFAULTS: [u32; 3] = [19 * 1024, 2, 1];
const ARGON2_MIN_M: u32 = 8;
const ARGON2_M_PER_LANE: u64 = 8;
const ARGON2_MAX_M: u32 = 262_144;
const ARGON2_MAX_T: u32 = 16;
const ARGON2_MAX_P: u32 = 16;
const ARGON2_MAX_M_TIMES_T: u64 = 2_097_152;
const ARGON2_LANES: RangeInclusive<u32> = 1..=0xFF_FFFF;
const ARGON2_MAX_KEYID_LEN: usize = 8;
const ARGON2_MAX_DATA_LEN: usize = 32;
const ARGON2_VERSIONS: [u32; 2] = [0x10, 0x13];

const PBKDF2_DEFAULTS: [u32; 2] = [600_000, 32];
const PBKDF2_MIN_ROUNDS: u32 = 1000;
const PBKDF2_MAX_OUTPUT_LEN: u32 = 64;
const PBKDF2_OUTPUT_LEN: RangeInclusive<u32> = 10..=PBKDF2_MAX_OUTPUT_LEN;
const PBKDF2_EACH_ROUNDS: RangeInclusive<u32> = PBKDF2_MIN_ROUNDS..=u32::MAX;
const PBKDF2_EACH_OUTPUT_LEN: RangeInclusive<u32> = 0..=PBKDF2_MAX_OUTPUT_LEN;
const PBKDF2_MAX_ROUNDS: u32 = 2_000_000;

const SCRYPT_DEFAULTS: [u32; 3] = [17, 8, 1];
const SCRYPT_LOG_N_BITS: u32 = 64;
const SCRYPT_EACH_LOG_N: RangeInclusive<u32> = 0..=u8::MAX as u32;
const SCRYPT_BLOCK: u64 = 128;
const SCRYPT_MAX_R_TIMES_P: u32 = 0x4000_0000;
const SCRYPT_MAX_LOG_N: u32 = 20;
const SCRYPT_MAX_R: u32 = 16;
const SCRYPT_MAX_P: u32 = 16;
const SCRYPT_MAX_MEMORY: u64 = 256 * 1024 * 1024;
const SCRYPT_MAX_N_R_P: u64 = 8_388_608;

const ANY_DECIMAL: RangeInclusive<u32> = 0..=u32::MAX;
const MAX_B64_PARAM_LEN: usize = ARGON2_MAX_DATA_LEN;

enum Param {
    Decimal {
        slot: usize,
        each: RangeInclusive<u32>,
    },
    B64 {
        max_len: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unfit {
    Malformed,
    TooCostly,
}

impl Unfit {
    pub(super) fn refusal(self, scheme: HashScheme) -> HashRefusal {
        match self {
            Unfit::Malformed => HashRefusal::Malformed(scheme),
            Unfit::TooCostly => HashRefusal::TooCostly(scheme),
        }
    }

    pub(super) fn malformed_unless(valid: bool) -> Result<(), Unfit> {
        if valid { Ok(()) } else { Err(Unfit::Malformed) }
    }

    fn costly_unless(fits: bool) -> Result<(), Unfit> {
        if fits { Ok(()) } else { Err(Unfit::TooCostly) }
    }
}

fn bounded(digits: &str, range: RangeInclusive<u32>, max: u32) -> Result<(), Unfit> {
    let rounds = digits
        .parse::<u32>()
        .ok()
        .filter(|rounds| !digits.starts_with('0') && range.contains(rounds))
        .ok_or(Unfit::Malformed)?;
    Unfit::costly_unless(rounds <= max)
}

pub(super) fn sha_crypt(body: &str) -> Result<(), Unfit> {
    match body
        .strip_prefix("rounds=")
        .and_then(|rest| rest.split_once('$'))
    {
        Some((rounds, _)) => bounded(rounds, SHA_CRYPT_ROUNDS, SHA_CRYPT_MAX_ROUNDS),
        None => Ok(()),
    }
}

pub(super) fn sha1_crypt(body: &str) -> Result<(), Unfit> {
    let (rounds, _) = body.split_once('$').ok_or(Unfit::Malformed)?;
    bounded(rounds, SHA1_CRYPT_ROUNDS, SHA1_CRYPT_MAX_ROUNDS)
}

pub(super) fn bcrypt(body: &str) -> Result<(), Unfit> {
    let cost = body
        .split_once('$')
        .and_then(|(cost, _)| cost.parse::<u32>().ok())
        .filter(|cost| BCRYPT_COSTS.contains(cost))
        .ok_or(Unfit::Malformed)?;
    Unfit::costly_unless(cost <= BCRYPT_MAX_COST)
}

pub(super) fn phc(s: &str, ident: &str) -> Result<PasswordHash, Unfit> {
    PasswordHash::new(s)
        .ok()
        .filter(|h| h.hash.is_some() && h.salt.is_some() && h.algorithm.as_str() == ident)
        .ok_or(Unfit::Malformed)
}

fn params<const N: usize>(
    hash: &PasswordHash,
    mut values: [u32; N],
    param: impl Fn(&[u8]) -> Option<&'static Param>,
) -> Result<[u32; N], Unfit> {
    for (name, value) in hash.params.iter() {
        match param(name.as_str().as_bytes()).ok_or(Unfit::Malformed)? {
            Param::Decimal { slot, each } => {
                let value = value
                    .decimal()
                    .ok()
                    .filter(|value| each.contains(value))
                    .ok_or(Unfit::Malformed)?;
                *values.get_mut(*slot).ok_or(Unfit::Malformed)? = value;
            }
            Param::B64 { max_len } => {
                let mut buf = [0_u8; MAX_B64_PARAM_LEN];
                let buf = buf.get_mut(..*max_len).ok_or(Unfit::Malformed)?;
                value.b64_decode(buf).map_err(|_| Unfit::Malformed)?;
            }
        }
    }
    Ok(values)
}

pub(super) fn argon2(hash: &PasswordHash) -> Result<(), Unfit> {
    Unfit::malformed_unless(
        hash.version
            .is_none_or(|version| ARGON2_VERSIONS.contains(&version)),
    )?;
    let [m, t, p] = params(hash, ARGON2_DEFAULTS, |name| {
        hashify::map!(name, Param,
            "m" => Param::Decimal { slot: 0, each: ANY_DECIMAL },
            "t" => Param::Decimal { slot: 1, each: ANY_DECIMAL },
            "p" => Param::Decimal { slot: 2, each: ANY_DECIMAL },
            "keyid" => Param::B64 { max_len: ARGON2_MAX_KEYID_LEN },
            "data" => Param::B64 { max_len: ARGON2_MAX_DATA_LEN },
        )
    })?;
    Unfit::malformed_unless(
        m >= ARGON2_MIN_M
            && t >= 1
            && ARGON2_LANES.contains(&p)
            && u64::from(m) >= u64::from(p) * ARGON2_M_PER_LANE,
    )?;
    Unfit::costly_unless(
        m <= ARGON2_MAX_M
            && t <= ARGON2_MAX_T
            && p <= ARGON2_MAX_P
            && u64::from(m)
                .checked_mul(u64::from(t))
                .is_some_and(|work| work <= ARGON2_MAX_M_TIMES_T),
    )
}

pub(super) fn pbkdf2(hash: &PasswordHash) -> Result<(), Unfit> {
    Unfit::malformed_unless(hash.version.is_none())?;
    let [rounds, output_len] = params(hash, PBKDF2_DEFAULTS, |name| {
        hashify::map!(name, Param,
            "i" => Param::Decimal { slot: 0, each: PBKDF2_EACH_ROUNDS },
            "l" => Param::Decimal { slot: 1, each: PBKDF2_EACH_OUTPUT_LEN },
        )
    })?;
    let output_matches = hash
        .hash
        .is_some_and(|output| u32::try_from(output.len()).is_ok_and(|len| len == output_len));
    Unfit::malformed_unless(
        rounds >= PBKDF2_MIN_ROUNDS && PBKDF2_OUTPUT_LEN.contains(&output_len) && output_matches,
    )?;
    Unfit::costly_unless(rounds <= PBKDF2_MAX_ROUNDS)
}

pub(super) fn scrypt(hash: &PasswordHash) -> Result<(), Unfit> {
    Unfit::malformed_unless(hash.version.is_none())?;
    let [log_n, r, p] = params(hash, SCRYPT_DEFAULTS, |name| {
        hashify::map!(name, Param,
            "ln" => Param::Decimal { slot: 0, each: SCRYPT_EACH_LOG_N },
            "r" => Param::Decimal { slot: 1, each: ANY_DECIMAL },
            "p" => Param::Decimal { slot: 2, each: ANY_DECIMAL },
        )
    })?;
    Unfit::malformed_unless(log_n < SCRYPT_LOG_N_BITS && r > 0 && p > 0)?;
    let lanes_fit = r.wrapping_mul(p) < SCRYPT_MAX_R_TIMES_P;
    let (r, p) = (u64::from(r), u64::from(p));
    let n = 1_u64 << log_n;
    let memory = (SCRYPT_BLOCK * r).checked_mul(n);
    Unfit::malformed_unless(
        memory.is_some() && (SCRYPT_BLOCK * r).checked_mul(p).is_some() && lanes_fit,
    )?;
    Unfit::costly_unless(
        log_n <= SCRYPT_MAX_LOG_N
            && r <= u64::from(SCRYPT_MAX_R)
            && p <= u64::from(SCRYPT_MAX_P)
            && memory.is_some_and(|memory| memory <= SCRYPT_MAX_MEMORY)
            && n.checked_mul(r)
                .and_then(|nr| nr.checked_mul(p))
                .is_some_and(|nrp| nrp <= SCRYPT_MAX_N_R_P),
    )
}
