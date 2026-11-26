/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};

use aws_lc_rs::digest::{self, SHA256};
use aws_lc_rs::rand::{self, SystemRandom};
use aws_lc_rs::signature::{KeyPair, RSA_PKCS1_SHA256, RSA_PSS_SHA256, RsaEncoding, RsaKeyPair};
use encodify::base64::URL_SAFE_NO_PAD;
use encodify::pem::STANDARD as PEM;
use serde::Serialize;
use zeroize::Zeroizing;

const TYP: &str = "JWT";
const CERTIFICATE_LABEL: &str = "CERTIFICATE";
const JTI_BYTES: usize = 16;
const JTI_LEN: usize = 36;

#[derive(Debug, thiserror::Error)]
pub enum JwtError {
    #[error("no {0} block found in the PEM input")]
    MissingPem(&'static str),
    #[error("malformed PEM: {0}")]
    Pem(String),
    #[error("encrypted private keys are not supported; decrypt the key first")]
    EncryptedKey,
    #[error("unusable RSA private key: {0}")]
    Key(String),
    #[error("the certificate does not hold the public key of this private key")]
    KeyMismatch,
    #[error("RSA signing failed")]
    Sign,
    #[error("random number generator failed")]
    Random,
    #[error("JWT encoding: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JwsAlgorithm {
    Rs256,
    Ps256,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyId<'a> {
    Omitted,
    Kid(&'a str),
    CertSha256(&'a Thumbprint),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumbprint(Box<str>);

pub struct RsaSigner {
    key: RsaKeyPair,
}

#[derive(Serialize)]
struct Header<'a> {
    alg: &'static str,
    typ: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    kid: Option<&'a str>,
    #[serde(rename = "x5t#S256", skip_serializing_if = "Option::is_none")]
    x5t_s256: Option<&'a str>,
}

#[derive(Clone, Copy)]
enum PemKey {
    Pkcs8,
    Pkcs1,
    Encrypted,
}

impl JwsAlgorithm {
    pub fn name(self) -> &'static str {
        match self {
            JwsAlgorithm::Rs256 => "RS256",
            JwsAlgorithm::Ps256 => "PS256",
        }
    }

    fn encoding(self) -> &'static dyn RsaEncoding {
        match self {
            JwsAlgorithm::Rs256 => &RSA_PKCS1_SHA256,
            JwsAlgorithm::Ps256 => &RSA_PSS_SHA256,
        }
    }
}

impl Thumbprint {
    pub fn of_der(certificate: &[u8]) -> Thumbprint {
        let digest = digest::digest(&SHA256, certificate);
        Thumbprint(URL_SAFE_NO_PAD.encode(digest.as_ref()).into_boxed_str())
    }

    pub fn of_pem(pem: &[u8]) -> Result<Thumbprint, JwtError> {
        certificate_der(pem).map(|der| Thumbprint::of_der(&der))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl RsaSigner {
    pub fn from_pem(pem: &[u8]) -> Result<RsaSigner, JwtError> {
        for block in PEM.blocks(pem) {
            let block = block.map_err(|e| JwtError::Pem(e.to_string()))?;
            let kind = hashify::map!(
                block.label.as_bytes(),
                PemKey,
                "PRIVATE KEY" => PemKey::Pkcs8,
                "RSA PRIVATE KEY" => PemKey::Pkcs1,
                "ENCRYPTED PRIVATE KEY" => PemKey::Encrypted,
            );
            let contents = Zeroizing::new(block.contents);
            match kind {
                Some(PemKey::Pkcs8) => return RsaSigner::from_pkcs8(&contents),
                Some(PemKey::Pkcs1) => {
                    return RsaKeyPair::from_der(&contents)
                        .map(|key| RsaSigner { key })
                        .map_err(|e| JwtError::Key(e.to_string()));
                }
                Some(PemKey::Encrypted) => return Err(JwtError::EncryptedKey),
                None => {}
            }
        }
        Err(JwtError::MissingPem("PRIVATE KEY"))
    }

    pub fn from_pkcs8(der: &[u8]) -> Result<RsaSigner, JwtError> {
        RsaKeyPair::from_pkcs8(der)
            .map(|key| RsaSigner { key })
            .map_err(|e| JwtError::Key(e.to_string()))
    }

    pub fn public_key_der(&self) -> &[u8] {
        self.key.public_key().as_ref()
    }

    pub fn sign(&self, alg: JwsAlgorithm, message: &[u8]) -> Result<Vec<u8>, JwtError> {
        let mut signature = vec![0; self.key.public_modulus_len()];
        self.key
            .sign(
                alg.encoding(),
                &SystemRandom::new(),
                message,
                &mut signature,
            )
            .map_err(|_| JwtError::Sign)?;
        Ok(signature)
    }

    pub fn compact(
        &self,
        alg: JwsAlgorithm,
        key_id: KeyId<'_>,
        claims: &impl Serialize,
    ) -> Result<String, JwtError> {
        self.compact_json(alg, key_id, &serde_json::to_vec(claims)?)
    }

    fn compact_json(
        &self,
        alg: JwsAlgorithm,
        key_id: KeyId<'_>,
        claims: &[u8],
    ) -> Result<String, JwtError> {
        let (kid, x5t_s256) = match key_id {
            KeyId::Omitted => (None, None),
            KeyId::Kid(kid) => (Some(kid), None),
            KeyId::CertSha256(thumbprint) => (None, Some(thumbprint.as_str())),
        };
        let header = serde_json::to_vec(&Header {
            alg: alg.name(),
            typ: TYP,
            kid,
            x5t_s256,
        })?;
        let modulus = self.key.public_modulus_len();
        let mut out = String::with_capacity(
            URL_SAFE_NO_PAD.encoded_len(header.len())
                + URL_SAFE_NO_PAD.encoded_len(claims.len())
                + URL_SAFE_NO_PAD.encoded_len(modulus)
                + 2,
        );
        URL_SAFE_NO_PAD.encode_append(&header, &mut out);
        out.push('.');
        URL_SAFE_NO_PAD.encode_append(claims, &mut out);
        let signature = self.sign(alg, out.as_bytes())?;
        out.push('.');
        URL_SAFE_NO_PAD.encode_append(&signature, &mut out);
        Ok(out)
    }
}

impl fmt::Debug for RsaSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RsaSigner({} bits)", self.key.public_modulus_len() * 8)
    }
}

pub fn certificate_der(pem: &[u8]) -> Result<Vec<u8>, JwtError> {
    for block in PEM.blocks(pem) {
        let block = block.map_err(|e| JwtError::Pem(e.to_string()))?;
        if block.label == CERTIFICATE_LABEL {
            return Ok(block.contents);
        }
        drop(Zeroizing::new(block.contents));
    }
    Err(JwtError::MissingPem(CERTIFICATE_LABEL))
}

pub fn random_jti() -> Result<String, JwtError> {
    let mut bytes = [0u8; JTI_BYTES];
    rand::fill(&mut bytes).map_err(|_| JwtError::Random)?;
    let [_, _, _, _, _, _, version, _, variant, ..] = &mut bytes;
    *version = (*version & 0x0f) | 0x40;
    *variant = (*variant & 0x3f) | 0x80;
    let mut out = String::with_capacity(JTI_LEN);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/jwt/tests.rs"]
mod tests;
