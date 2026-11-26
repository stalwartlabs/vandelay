/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;

use aws_lc_rs::digest::{SHA256, digest};
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs::default_provider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::config::TlsSource;
use crate::error::WebError;

const ALPN_HTTP1: &[u8] = b"http/1.1";

pub struct Tls {
    pub config: Arc<ServerConfig>,
    pub generated: Option<Box<str>>,
}

impl Tls {
    pub fn load(source: &TlsSource, names: Vec<String>) -> Result<Tls, WebError> {
        let (chain, key, generated) = match source {
            TlsSource::Files { cert, key } => (read_chain(cert)?, read_key(key)?, None),
            TlsSource::SelfSigned => {
                let certified = rcgen::generate_simple_self_signed(names)
                    .map_err(|error| WebError::Tls(error.to_string().into()))?;
                let der = certified.cert.der().clone();
                let fingerprint = fingerprint(&der);
                let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                    certified.signing_key.serialize_der(),
                ));
                (vec![der], key, Some(fingerprint))
            }
        };
        let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|error| WebError::Tls(error.to_string().into()))?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|error| WebError::Tls(error.to_string().into()))?;
        config.alpn_protocols = vec![ALPN_HTTP1.to_vec()];
        Ok(Tls {
            config: Arc::new(config),
            generated,
        })
    }
}

pub fn fingerprint(der: &[u8]) -> Box<str> {
    let hash = digest(&SHA256, der);
    let bytes = hash.as_ref();
    let mut out = String::with_capacity(bytes.len() * 3);
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            out.push(':');
        }
        let _ = write!(out, "{byte:02X}");
    }
    out.into_boxed_str()
}

fn read_chain(path: &Path) -> Result<Vec<CertificateDer<'static>>, WebError> {
    let refused = |reason: String| WebError::TlsFile {
        path: path.to_owned(),
        reason: reason.into(),
    };
    let chain = CertificateDer::pem_file_iter(path)
        .map_err(|error| refused(error.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| refused(error.to_string()))?;
    if chain.is_empty() {
        return Err(refused("no certificate in the file".into()));
    }
    Ok(chain)
}

fn read_key(path: &Path) -> Result<PrivateKeyDer<'static>, WebError> {
    PrivateKeyDer::from_pem_file(path).map_err(|error| WebError::TlsFile {
        path: path.to_owned(),
        reason: error.to_string().into(),
    })
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/web/src/tls/tests.rs"]
mod tests;
