/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};
use std::fs;
use std::io::ErrorKind;

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::{hmac, rand};
use encodify::hex::decode_pair;
use serde::de::DeserializeOwned;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use time::OffsetDateTime;

use super::atomic::{Access, remove_if_present, write_atomic};
use super::lock::ProjectLock;
use super::{ProjectDir, ProjectError};
use crate::flow::api::PROTOCOL_VERSION;

const TOKEN_BYTES: usize = 32;
const NONCE_BYTES: usize = 32;
const PROOF_BYTES: usize = 32;
const PROOF_CONTEXT: &[u8] = b"vandelay-control-proof-v1";
const VANDELAY_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunnerKind {
    Foreground,
    Detached,
    Embedded,
}

impl RunnerKind {
    pub fn name(self) -> &'static str {
        match self {
            RunnerKind::Foreground => "foreground",
            RunnerKind::Detached => "detached",
            RunnerKind::Embedded => "embedded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerInfo {
    pub pid: u32,
    pub port: u16,
    pub token: ControlToken,
    pub mode: RunnerKind,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) protocol: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) vandelay: Option<Box<str>>,
}

#[derive(Deserialize)]
struct RunnerProtocol {
    #[serde(default)]
    protocol: Value,
    #[serde(default)]
    vandelay: Value,
}

#[derive(Deserialize)]
struct RunnerPid {
    pid: u32,
}

impl RunnerInfo {
    pub fn new(
        pid: u32,
        port: u16,
        token: ControlToken,
        mode: RunnerKind,
        started_at: OffsetDateTime,
    ) -> RunnerInfo {
        RunnerInfo {
            pid,
            port,
            token,
            mode,
            started_at,
            protocol: Some(PROTOCOL_VERSION),
            vandelay: Some(VANDELAY_VERSION.into()),
        }
    }

    pub fn read(dir: &ProjectDir) -> Result<Option<RunnerInfo>, ProjectError> {
        read_json(dir)
    }

    pub fn live_pid(dir: &ProjectDir) -> Result<Option<u32>, ProjectError> {
        if !dir.runner_file().exists() || !ProjectLock::is_held(dir)? {
            return Ok(None);
        }
        Ok(read_json::<RunnerPid>(dir)?.map(|RunnerPid { pid }| pid))
    }

    pub fn check_protocol(dir: &ProjectDir) -> Result<(), ProjectError> {
        let Some(RunnerProtocol { protocol, vandelay }) = read_json::<RunnerProtocol>(dir)? else {
            return Ok(());
        };
        let runner_protocol = protocol.as_u64().and_then(|n| u32::try_from(n).ok());
        if runner_protocol == Some(PROTOCOL_VERSION) {
            return Ok(());
        }
        Err(ProjectError::RunnerVersion {
            runner_protocol,
            runner_version: vandelay.as_str().map(Into::into),
        })
    }

    pub fn write(&self, dir: &ProjectDir) -> Result<(), ProjectError> {
        let path = dir.runner_file();
        let bytes = serde_json::to_vec(self).map_err(|error| ProjectError::RunnerFile {
            path: path.clone(),
            reason: error.to_string().into(),
        })?;
        write_atomic(&path, &bytes, Access::Private)
    }

    pub fn remove(dir: &ProjectDir) -> Result<(), ProjectError> {
        remove_if_present(&dir.runner_file())
    }
}

fn read_json<T: DeserializeOwned>(dir: &ProjectDir) -> Result<Option<T>, ProjectError> {
    let path = dir.runner_file();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(ProjectError::Io { path, source }),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| ProjectError::RunnerFile {
            path,
            reason: error.to_string().into(),
        })
}

#[derive(Clone, PartialEq, Eq)]
pub struct ControlToken([u8; TOKEN_BYTES]);

impl ControlToken {
    pub fn generate() -> Result<ControlToken, ProjectError> {
        let mut bytes = [0u8; TOKEN_BYTES];
        rand::fill(&mut bytes).map_err(|_| ProjectError::Random)?;
        Ok(ControlToken(bytes))
    }

    pub fn verify(&self, presented: &[u8]) -> bool {
        verify_slices_are_equal(&self.0, presented).is_ok()
    }

    pub fn as_bytes(&self) -> &[u8; TOKEN_BYTES] {
        &self.0
    }

    pub fn parse(hex: &str) -> Option<ControlToken> {
        decode_hex(hex).map(ControlToken)
    }

    pub fn prove(&self, nonce: &ControlNonce) -> ControlProof {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.0);
        let mut context = hmac::Context::with_key(&key);
        context.update(PROOF_CONTEXT);
        context.update(&nonce.0);
        let mut proof = [0u8; PROOF_BYTES];
        proof.copy_from_slice(context.sign().as_ref());
        ControlProof(proof)
    }

    pub fn proves(&self, nonce: &ControlNonce, proof: &ControlProof) -> bool {
        verify_slices_are_equal(&self.prove(nonce).0, &proof.0).is_ok()
    }
}

#[derive(Clone, Copy)]
pub struct ControlNonce([u8; NONCE_BYTES]);

impl ControlNonce {
    pub fn generate() -> Result<ControlNonce, ProjectError> {
        let mut bytes = [0u8; NONCE_BYTES];
        rand::fill(&mut bytes).map_err(|_| ProjectError::Random)?;
        Ok(ControlNonce(bytes))
    }

    pub fn parse(hex: &str) -> Option<ControlNonce> {
        decode_hex(hex).map(ControlNonce)
    }
}

#[derive(Clone, Copy)]
pub struct ControlProof([u8; PROOF_BYTES]);

impl ControlProof {
    pub fn parse(hex: &str) -> Option<ControlProof> {
        decode_hex(hex).map(ControlProof)
    }
}

fn decode_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let (pairs, []) = hex.as_bytes().as_chunks::<2>() else {
        return None;
    };
    if pairs.len() != N {
        return None;
    }
    let mut bytes = [0u8; N];
    for (byte, &[high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = decode_pair(high, low)?;
    }
    Some(bytes)
}

fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

fn serialize_hex<S: Serializer>(
    value: &impl fmt::Display,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut hex = String::with_capacity(TOKEN_BYTES * 2);
    let _ = write!(hex, "{value}");
    serializer.serialize_str(&hex)
}

impl fmt::Display for ControlToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl fmt::Display for ControlNonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl fmt::Display for ControlProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl fmt::Debug for ControlNonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ControlNonce({self})")
    }
}

impl fmt::Debug for ControlProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ControlProof({self})")
    }
}

impl Serialize for ControlNonce {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_hex(self, serializer)
    }
}

impl Serialize for ControlProof {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_hex(self, serializer)
    }
}

impl fmt::Debug for ControlToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ControlToken(..)")
    }
}

impl Serialize for ControlToken {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_hex(self, serializer)
    }
}

impl<'de> Deserialize<'de> for ControlToken {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<ControlToken, D::Error> {
        let hex = String::deserialize(deserializer)?;
        ControlToken::parse(&hex).ok_or_else(|| D::Error::custom("invalid control token"))
    }
}
