/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod format;
pub mod handle;
pub mod password;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::rand;
use encodify::base64::STANDARD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use vandelay_engine::net::token::Secret;
use zeroize::Zeroizing;

use self::format::{Header, Kdf, SALT_LEN};
pub use self::handle::{AnswerReads, Answered, Generation, VaultHandle, VaultThread};
use self::password::{TempKey, TempPassword, TempPasswords};
use crate::plan::provisioning::{TEMP_PASSWORD_LENGTH_MAX, TEMP_PASSWORD_LENGTH_MIN};
use crate::project::ProjectError;
use crate::project::atomic::{Access, sync_parent, temp_path, write_atomic, write_new};
use crate::project::id::ProjectId;

const KEY_LEN: usize = 32;
const ESCAPE_FACTOR: usize = 6;
const ENTRY_OVERHEAD: usize = 6;
const MAP_OVERHEAD: usize = 2;
const KEY_FILE_CONTEXT: &str = "vandelay 2026-11-20 secrets.vault key file";

pub enum Unlock {
    Passphrase(Zeroizing<String>),
    KeyFile(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultFile {
    Present,
    Missing,
}

pub struct Vault {
    path: PathBuf,
    aad_suffix: Box<str>,
    header: Header,
    key: Zeroizing<[u8; KEY_LEN]>,
    entries: BTreeMap<Box<str>, VaultValue>,
}

struct VaultValue(Secret);

impl Vault {
    pub fn open(path: &Path, project: &ProjectId, unlock: &Unlock) -> Result<Vault, ProjectError> {
        let file = match fs::read(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(ProjectError::VaultMissing {
                    path: path.to_path_buf(),
                });
            }
            Err(source) => {
                return Err(ProjectError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let (header, nonce, header_len) = Header::decode(&file)?;
        let (aad_head, sealed) = file
            .split_at_checked(header_len)
            .ok_or(ProjectError::VaultMalformed)?;
        let key = derive(header, unlock)?;
        let mut plain = Zeroizing::new(sealed.to_vec());
        let aad = aad(aad_head, project.as_str());
        let opened = cipher(&key)?
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&aad),
                &mut plain,
            )
            .map_err(|_| ProjectError::VaultKey)?;
        let entries = serde_json::from_slice(opened).map_err(|_| ProjectError::VaultMalformed)?;
        Ok(Vault {
            path: path.to_path_buf(),
            aad_suffix: project.as_str().into(),
            header,
            key,
            entries,
        })
    }

    pub fn create(
        path: &Path,
        project: &ProjectId,
        unlock: &Unlock,
    ) -> Result<Vault, ProjectError> {
        let kdf = match unlock {
            Unlock::Passphrase(_) => Kdf::argon2id(),
            Unlock::KeyFile(_) => Kdf::KeyFile,
        };
        Vault::create_with(path, project, unlock, kdf)
    }

    fn create_with(
        path: &Path,
        project: &ProjectId,
        unlock: &Unlock,
        kdf: Kdf,
    ) -> Result<Vault, ProjectError> {
        let mut salt = [0u8; SALT_LEN];
        rand::fill(&mut salt).map_err(|_| ProjectError::Random)?;
        let header = Header { kdf, salt };
        let vault = Vault {
            path: path.to_path_buf(),
            aad_suffix: project.as_str().into(),
            header,
            key: derive(header, unlock)?,
            entries: BTreeMap::new(),
        };
        write_new(path, &vault.seal()?, Access::Private)?;
        Ok(vault)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn kdf(&self) -> Kdf {
        self.header.kdf
    }

    pub fn get(&self, key: &str) -> Option<&Secret> {
        self.entries.get(key).map(|VaultValue(secret)| secret)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(AsRef::as_ref)
    }

    pub fn insert(&mut self, key: &str, value: Secret) -> Result<(), ProjectError> {
        let previous = self.entries.insert(key.into(), VaultValue(value));
        self.persist().inspect_err(|_| {
            match previous {
                Some(previous) => self.entries.insert(key.into(), previous),
                None => self.entries.remove(key),
            };
        })
    }

    pub fn remove(&mut self, key: &str) -> Result<bool, ProjectError> {
        let Some(previous) = self.entries.remove(key) else {
            return Ok(false);
        };
        self.persist().map(|()| true).inspect_err(|_| {
            self.entries.insert(key.into(), previous);
        })
    }

    pub fn temp_passwords(
        &mut self,
        keys: &[TempKey],
        length: u8,
    ) -> Result<TempPasswords, ProjectError> {
        if !(TEMP_PASSWORD_LENGTH_MIN..=TEMP_PASSWORD_LENGTH_MAX).contains(&length) {
            return Err(ProjectError::TempPasswordLength { length });
        }
        let mut added = Vec::new();
        let minted = self.mint(keys, length, &mut added).and_then(|()| {
            if added.is_empty() {
                Ok(())
            } else {
                self.persist()
            }
        });
        if let Err(error) = minted {
            for key in added {
                self.entries.remove(key);
            }
            return Err(error);
        }
        let mut passwords = TempPasswords::with_capacity(keys.len());
        for key in keys {
            let secret = self.get(key.as_str()).ok_or(ProjectError::VaultMalformed)?;
            passwords.insert(key, secret);
        }
        Ok(passwords)
    }

    pub fn stored_temp_passwords(&self, keys: &[TempKey]) -> TempPasswords {
        let mut passwords = TempPasswords::with_capacity(keys.len());
        for key in keys {
            if let Some(secret) = self.get(key.as_str()) {
                passwords.insert(key, secret);
            }
        }
        passwords
    }

    fn mint<'k>(
        &mut self,
        keys: &'k [TempKey],
        length: u8,
        added: &mut Vec<&'k str>,
    ) -> Result<(), ProjectError> {
        for key in keys {
            if self.entries.contains_key(key.as_str()) {
                continue;
            }
            let generated = TempPassword::generate(length)?;
            self.entries
                .insert(key.as_str().into(), VaultValue(generated.into_secret()));
            added.push(key.as_str());
        }
        Ok(())
    }

    pub fn wipe(path: &Path) -> Result<bool, ProjectError> {
        let temp = temp_path(path)?;
        let leftover = overwrite_and_remove(&temp)?;
        Ok(overwrite_and_remove(path)? || leftover)
    }

    fn persist(&self) -> Result<(), ProjectError> {
        write_atomic(&self.path, &self.seal()?, Access::Private)
    }

    fn seal(&self) -> Result<Vec<u8>, ProjectError> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::fill(&mut nonce).map_err(|_| ProjectError::Random)?;
        let mut file = Vec::new();
        self.header.encode(&nonce, &mut file);
        let aad = aad(&file, &self.aad_suffix);
        let mut sealed = Zeroizing::new(Vec::with_capacity(self.plaintext_estimate()));
        serde_json::to_writer(&mut *sealed, &self.entries).map_err(|_| ProjectError::VaultSeal)?;
        cipher(&self.key)?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&aad),
                &mut *sealed,
            )
            .map_err(|_| ProjectError::VaultSeal)?;
        file.extend_from_slice(&sealed);
        Ok(file)
    }

    fn plaintext_estimate(&self) -> usize {
        self.entries
            .iter()
            .map(|(key, VaultValue(value))| {
                (key.len() + value.expose().len()).saturating_mul(ESCAPE_FACTOR) + ENTRY_OVERHEAD
            })
            .sum::<usize>()
            .saturating_add(MAP_OVERHEAD + AES_256_GCM.tag_len())
    }
}

impl Unlock {
    pub fn generate_key_file(path: &Path) -> Result<(), ProjectError> {
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        rand::fill(key.as_mut_slice()).map_err(|_| ProjectError::Random)?;
        let encoded = Zeroizing::new(STANDARD.encode(key.as_slice()));
        write_new(path, encoded.as_bytes(), Access::Private)
    }
}

fn overwrite_and_remove(path: &Path) -> Result<bool, ProjectError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(ProjectError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !meta.file_type().is_file() {
        return Err(ProjectError::Io {
            path: path.to_path_buf(),
            source: ErrorKind::InvalidInput.into(),
        });
    }
    let len = usize::try_from(meta.len()).map_err(|_| ProjectError::VaultMalformed)?;
    let mut noise = vec![0u8; len];
    rand::fill(&mut noise).map_err(|_| ProjectError::Random)?;
    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(ProjectError::io(path))?;
    file.write_all(&noise)
        .and_then(|()| file.sync_all())
        .map_err(ProjectError::io(path))?;
    drop(file);
    fs::remove_file(path).map_err(ProjectError::io(path))?;
    sync_parent(path)?;
    Ok(true)
}

fn derive(header: Header, unlock: &Unlock) -> Result<Zeroizing<[u8; KEY_LEN]>, ProjectError> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    match (header.kdf, unlock) {
        (
            Kdf::Argon2id {
                memory_kib,
                passes,
                lanes,
            },
            Unlock::Passphrase(passphrase),
        ) => {
            let params = Params::new(memory_kib, passes, lanes, Some(KEY_LEN))
                .map_err(|_| ProjectError::VaultMalformed)?;
            Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
                .hash_password_into(passphrase.as_bytes(), &header.salt, key.as_mut_slice())
                .map_err(|_| ProjectError::VaultKey)?;
        }
        (Kdf::KeyFile, Unlock::KeyFile(path)) => {
            let text = Zeroizing::new(fs::read(path).map_err(ProjectError::io(path))?);
            let material = Zeroizing::new(
                STANDARD
                    .decode(text.trim_ascii())
                    .map_err(|_| ProjectError::KeyFile { path: path.clone() })?,
            );
            if material.len() != KEY_LEN {
                return Err(ProjectError::KeyFile { path: path.clone() });
            }
            let mut hasher = blake3::Hasher::new_derive_key(KEY_FILE_CONTEXT);
            hasher.update(&material).update(&header.salt);
            key.copy_from_slice(hasher.finalize().as_bytes());
        }
        (Kdf::Argon2id { .. }, Unlock::KeyFile(_)) | (Kdf::KeyFile, Unlock::Passphrase(_)) => {
            return Err(ProjectError::VaultUnlockKind);
        }
    }
    Ok(key)
}

fn cipher(key: &[u8; KEY_LEN]) -> Result<LessSafeKey, ProjectError> {
    UnboundKey::new(&AES_256_GCM, key)
        .map(LessSafeKey::new)
        .map_err(|_| ProjectError::VaultKey)
}

fn aad(header: &[u8], project: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(header.len() + project.len());
    aad.extend_from_slice(header);
    aad.extend_from_slice(project.as_bytes());
    aad
}

impl Serialize for VaultValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.expose())
    }
}

impl<'de> Deserialize<'de> for VaultValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<VaultValue, D::Error> {
        let value = Zeroizing::new(String::deserialize(deserializer)?);
        Ok(VaultValue(Secret::from(value.as_str())))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/secrets/tests.rs"]
mod tests;
