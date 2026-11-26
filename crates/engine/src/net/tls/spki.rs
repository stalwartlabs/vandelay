/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rustls::CertificateError;

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const VERSION: u8 = 0xA0;
const SHORT_MAX: u8 = 0x7F;
const LONG_ONE: u8 = 0x81;
const LONG_TWO: u8 = 0x82;
const LONG_ONE_MIN: u8 = 0x80;
const LONG_TWO_MIN: u16 = 0x100;
const NO_UNUSED_BITS: u8 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubjectKey<'a> {
    pub info: &'a [u8],
    pub algorithm: &'a [u8],
    pub key: &'a [u8],
}

struct Der<'a>(&'a [u8]);

impl<'a> Der<'a> {
    fn read(&mut self, tag: u8) -> Result<(&'a [u8], &'a [u8]), CertificateError> {
        let input = self.0;
        let Some((&found, rest)) = input.split_first() else {
            return Err(CertificateError::BadEncoding);
        };
        if found != tag {
            return Err(CertificateError::BadEncoding);
        }
        let Some((&first, rest)) = rest.split_first() else {
            return Err(CertificateError::BadEncoding);
        };
        let (length, rest) = match first {
            0..=SHORT_MAX => (usize::from(first), rest),
            LONG_ONE => match rest.split_first() {
                Some((&length, rest)) if length >= LONG_ONE_MIN => (usize::from(length), rest),
                _ => return Err(CertificateError::BadEncoding),
            },
            LONG_TWO => match rest.split_first_chunk() {
                Some((&bytes, rest)) if u16::from_be_bytes(bytes) >= LONG_TWO_MIN => {
                    (usize::from(u16::from_be_bytes(bytes)), rest)
                }
                _ => return Err(CertificateError::BadEncoding),
            },
            _ => return Err(CertificateError::BadEncoding),
        };
        let (value, after) = rest
            .split_at_checked(length)
            .ok_or(CertificateError::BadEncoding)?;
        let element = input
            .get(..input.len() - after.len())
            .ok_or(CertificateError::BadEncoding)?;
        self.0 = after;
        Ok((element, value))
    }

    fn skip(&mut self, tag: u8) -> Result<(), CertificateError> {
        if self.0.first() == Some(&tag) {
            self.read(tag)?;
        }
        Ok(())
    }

    fn finish(&self) -> Result<(), CertificateError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(CertificateError::BadEncoding)
        }
    }
}

impl<'a> SubjectKey<'a> {
    pub fn of(certificate: &'a [u8]) -> Result<SubjectKey<'a>, CertificateError> {
        let mut outer = Der(certificate);
        let (_, signed) = outer.read(SEQUENCE)?;
        outer.finish()?;
        let (_, tbs) = Der(signed).read(SEQUENCE)?;
        let mut tbs = Der(tbs);
        tbs.skip(VERSION)?;
        tbs.read(INTEGER)?;
        let _signature = tbs.read(SEQUENCE)?;
        let _issuer = tbs.read(SEQUENCE)?;
        let _validity = tbs.read(SEQUENCE)?;
        let _subject = tbs.read(SEQUENCE)?;
        let (info, fields) = tbs.read(SEQUENCE)?;
        let mut fields = Der(fields);
        let (_, algorithm) = fields.read(SEQUENCE)?;
        let (_, bits) = fields.read(BIT_STRING)?;
        fields.finish()?;
        match bits.split_first() {
            Some((&NO_UNUSED_BITS, key)) => Ok(SubjectKey {
                info,
                algorithm,
                key,
            }),
            _ => Err(CertificateError::BadEncoding),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/tls/spki/tests.rs"]
mod tests;
