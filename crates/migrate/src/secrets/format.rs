/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use aws_lc_rs::aead::NONCE_LEN;

use crate::project::ProjectError;

pub(super) const MAGIC: &[u8; 8] = b"VDLYVLT1";
pub(super) const VERSION: u8 = 1;
pub(super) const SALT_LEN: usize = 16;
const KDF_ARGON2ID: u8 = 1;
const KDF_KEY_FILE: u8 = 2;
const ARGON2_PARAMS_LEN: usize = 12;
pub(super) const ARGON2_MEMORY_KIB: u32 = 64 * 1024;
pub(super) const ARGON2_PASSES: u32 = 3;
pub(super) const ARGON2_LANES: u32 = 1;
const ARGON2_MEMORY_MAX_KIB: u32 = 1024 * 1024;
const ARGON2_PASSES_MAX: u32 = 16;
const ARGON2_LANES_MAX: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kdf {
    Argon2id {
        memory_kib: u32,
        passes: u32,
        lanes: u32,
    },
    KeyFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Header {
    pub kdf: Kdf,
    pub salt: [u8; SALT_LEN],
}

impl Kdf {
    pub(super) const fn argon2id() -> Kdf {
        Kdf::Argon2id {
            memory_kib: ARGON2_MEMORY_KIB,
            passes: ARGON2_PASSES,
            lanes: ARGON2_LANES,
        }
    }
}

impl Header {
    pub(super) fn encode(&self, nonce: &[u8; NONCE_LEN], out: &mut Vec<u8>) {
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        match self.kdf {
            Kdf::Argon2id {
                memory_kib,
                passes,
                lanes,
            } => {
                out.push(KDF_ARGON2ID);
                out.extend_from_slice(&memory_kib.to_le_bytes());
                out.extend_from_slice(&passes.to_le_bytes());
                out.extend_from_slice(&lanes.to_le_bytes());
            }
            Kdf::KeyFile => out.push(KDF_KEY_FILE),
        }
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(nonce);
    }

    pub(super) fn decode(file: &[u8]) -> Result<(Header, [u8; NONCE_LEN], usize), ProjectError> {
        let malformed = || ProjectError::VaultMalformed;
        let rest = file.strip_prefix(MAGIC.as_slice()).ok_or_else(malformed)?;
        let (&version, rest) = rest.split_first().ok_or_else(malformed)?;
        if version != VERSION {
            return Err(ProjectError::UnsupportedFormat {
                file: "secrets.vault",
                found: u32::from(version),
                supported: u32::from(VERSION),
            });
        }
        let (&kdf, rest) = rest.split_first().ok_or_else(malformed)?;
        let (kdf, rest) = match kdf {
            KDF_ARGON2ID => {
                let (params, rest) = rest
                    .split_first_chunk::<ARGON2_PARAMS_LEN>()
                    .ok_or_else(malformed)?;
                let [m0, m1, m2, m3, t0, t1, t2, t3, p0, p1, p2, p3] = *params;
                let memory_kib = u32::from_le_bytes([m0, m1, m2, m3]);
                let passes = u32::from_le_bytes([t0, t1, t2, t3]);
                let lanes = u32::from_le_bytes([p0, p1, p2, p3]);
                if memory_kib > ARGON2_MEMORY_MAX_KIB
                    || passes > ARGON2_PASSES_MAX
                    || lanes > ARGON2_LANES_MAX
                {
                    return Err(malformed());
                }
                (
                    Kdf::Argon2id {
                        memory_kib,
                        passes,
                        lanes,
                    },
                    rest,
                )
            }
            KDF_KEY_FILE => (Kdf::KeyFile, rest),
            _ => return Err(malformed()),
        };
        let (salt, rest) = rest.split_first_chunk::<SALT_LEN>().ok_or_else(malformed)?;
        let (nonce, rest) = rest
            .split_first_chunk::<NONCE_LEN>()
            .ok_or_else(malformed)?;
        let header_len = file.len() - rest.len();
        Ok((Header { kdf, salt: *salt }, *nonce, header_len))
    }
}
