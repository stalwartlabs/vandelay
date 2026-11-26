/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::Serialize;

use crate::net::jwt::{
    JwsAlgorithm, JwtError, KeyId, RsaSigner, Thumbprint, certificate_der, random_jti,
};

const ASSERTION_LIFETIME_SECS: u64 = 600;
const CLOCK_SKEW_SECS: u64 = 10;

#[derive(Debug)]
pub struct AppCertificate {
    signer: RsaSigner,
    thumbprint: Thumbprint,
}

#[derive(Serialize)]
struct AssertionClaims<'a> {
    aud: &'a str,
    iss: &'a str,
    sub: &'a str,
    jti: &'a str,
    nbf: u64,
    iat: u64,
    exp: u64,
}

impl AppCertificate {
    pub fn new(signer: RsaSigner, thumbprint: Thumbprint) -> AppCertificate {
        AppCertificate { signer, thumbprint }
    }

    pub fn from_pem(key: &[u8], certificate: &[u8]) -> Result<AppCertificate, JwtError> {
        let signer = RsaSigner::from_pem(key)?;
        let der = certificate_der(certificate)?;
        let public = signer.public_key_der();
        if !der.windows(public.len()).any(|window| window == public) {
            return Err(JwtError::KeyMismatch);
        }
        Ok(AppCertificate {
            signer,
            thumbprint: Thumbprint::of_der(&der),
        })
    }

    pub fn thumbprint(&self) -> &Thumbprint {
        &self.thumbprint
    }

    pub fn assertion(
        &self,
        client_id: &str,
        token_endpoint: &str,
        now: u64,
    ) -> Result<String, JwtError> {
        let jti = random_jti()?;
        self.signer.compact(
            JwsAlgorithm::Ps256,
            KeyId::CertSha256(&self.thumbprint),
            &AssertionClaims {
                aud: token_endpoint,
                iss: client_id,
                sub: client_id,
                jti: &jti,
                nbf: now.saturating_sub(CLOCK_SKEW_SECS),
                iat: now.saturating_sub(CLOCK_SKEW_SECS),
                exp: now.saturating_add(ASSERTION_LIFETIME_SECS),
            },
        )
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/token/entra/tests.rs"]
mod tests;
