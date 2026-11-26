/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use zeroize::Zeroize;

pub const MAX_MESSAGE: usize = 32 * 1024 * 1024;
const MAX_DEPTH: u8 = 32;
const LONG_FORM: u8 = 0x80;
const MAX_LENGTH_OCTETS: usize = 4;
const MULTI_BYTE_TAG: u8 = 0x1F;
const TAG_CONTINUES: u8 = 0x80;
const MAX_TAG_OCTETS: usize = 4;

pub const BOOLEAN: u8 = 0x01;
pub const INTEGER: u8 = 0x02;
pub const OCTET_STRING: u8 = 0x04;
pub const ENUMERATED: u8 = 0x0A;
pub const SEQUENCE: u8 = 0x30;
pub const SET: u8 = 0x31;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BerError {
    #[error("truncated BER element")]
    Truncated,
    #[error("indefinite BER length")]
    IndefiniteLength,
    #[error("BER tag number too large")]
    TagTooLong,
    #[error("BER element of {0} bytes exceeds {MAX_MESSAGE} bytes")]
    TooLarge(usize),
    #[error("BER nesting deeper than {MAX_DEPTH}")]
    TooDeep,
    #[error("expected BER tag {expected:#04x}, found {found:#04x}")]
    UnexpectedTag { expected: u8, found: u8 },
    #[error("trailing data in BER element")]
    TrailingData,
    #[error("malformed BER integer")]
    BadInteger,
    #[error("malformed BER boolean")]
    BadBoolean,
    #[error("BER string is not UTF-8")]
    BadString,
}

#[derive(Debug, Clone, Copy)]
pub struct Reader<'a> {
    rest: &'a [u8],
    depth: u8,
}

impl<'a> Reader<'a> {
    pub fn new(input: &'a [u8]) -> Reader<'a> {
        Reader {
            rest: input,
            depth: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    pub fn peek_tag(&self) -> Option<u8> {
        self.rest.first().copied()
    }

    pub fn finish(&self) -> Result<(), BerError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(BerError::TrailingData)
        }
    }

    pub fn any(&mut self) -> Result<(u8, &'a [u8]), BerError> {
        let (&tag, mut rest) = self.rest.split_first().ok_or(BerError::Truncated)?;
        if tag & MULTI_BYTE_TAG == MULTI_BYTE_TAG {
            rest = Reader::skip_tag_number(rest)?;
        }
        let (len, header) = Reader::read_length(rest)?.ok_or(BerError::Truncated)?;
        let body = rest.get(header..).ok_or(BerError::Truncated)?;
        let (value, after) = body.split_at_checked(len).ok_or(BerError::Truncated)?;
        self.rest = after;
        Ok((tag, value))
    }

    pub fn frame_len(buf: &[u8]) -> Result<Option<usize>, BerError> {
        let Some((&tag, rest)) = buf.split_first() else {
            return Ok(None);
        };
        if tag != SEQUENCE {
            return Err(BerError::UnexpectedTag {
                expected: SEQUENCE,
                found: tag,
            });
        }
        Ok(Reader::read_length(rest)?.map(|(len, header)| 1 + header + len))
    }

    fn read_length(input: &[u8]) -> Result<Option<(usize, usize)>, BerError> {
        let Some((&first, rest)) = input.split_first() else {
            return Ok(None);
        };
        if first < LONG_FORM {
            return Ok(Some((usize::from(first), 1)));
        }
        if first == LONG_FORM {
            return Err(BerError::IndefiniteLength);
        }
        let count = usize::from(first & !LONG_FORM);
        if count > MAX_LENGTH_OCTETS {
            return Err(BerError::TooLarge(usize::MAX));
        }
        let Some(octets) = rest.get(..count) else {
            return Ok(None);
        };
        let len = octets
            .iter()
            .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
        if len > MAX_MESSAGE {
            return Err(BerError::TooLarge(len));
        }
        Ok(Some((len, 1 + count)))
    }

    fn skip_tag_number(input: &[u8]) -> Result<&[u8], BerError> {
        let mut rest = input;
        for _ in 0..MAX_TAG_OCTETS {
            let (&octet, after) = rest.split_first().ok_or(BerError::Truncated)?;
            rest = after;
            if octet & TAG_CONTINUES == 0 {
                return Ok(rest);
            }
        }
        Err(BerError::TagTooLong)
    }

    pub fn expect(&mut self, tag: u8) -> Result<&'a [u8], BerError> {
        let (found, value) = self.any()?;
        if found == tag {
            Ok(value)
        } else {
            Err(BerError::UnexpectedTag {
                expected: tag,
                found,
            })
        }
    }

    pub fn optional(&mut self, tag: u8) -> Result<Option<&'a [u8]>, BerError> {
        if self.peek_tag() == Some(tag) {
            self.expect(tag).map(Some)
        } else {
            Ok(None)
        }
    }

    pub fn nested(&self, value: &'a [u8]) -> Result<Reader<'a>, BerError> {
        if self.depth >= MAX_DEPTH {
            return Err(BerError::TooDeep);
        }
        Ok(Reader {
            rest: value,
            depth: self.depth + 1,
        })
    }

    pub fn constructed(&mut self, tag: u8) -> Result<Reader<'a>, BerError> {
        let value = self.expect(tag)?;
        self.nested(value)
    }

    pub fn unsigned(&mut self, tag: u8) -> Result<u32, BerError> {
        Reader::decode_unsigned(self.expect(tag)?)
    }

    pub fn boolean(&mut self, tag: u8) -> Result<bool, BerError> {
        match self.expect(tag)? {
            [0] => Ok(false),
            [_] => Ok(true),
            _ => Err(BerError::BadBoolean),
        }
    }

    fn decode_unsigned(value: &[u8]) -> Result<u32, BerError> {
        let (&first, _) = value.split_first().ok_or(BerError::BadInteger)?;
        if first & 0x80 != 0 {
            return Err(BerError::BadInteger);
        }
        let digits = match value {
            [0, rest @ ..] => rest,
            all => all,
        };
        if digits.len() > size_of::<u32>() {
            return Err(BerError::BadInteger);
        }
        Ok(digits
            .iter()
            .fold(0u32, |acc, &b| (acc << 8) | u32::from(b)))
    }
}

#[derive(Debug, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn reserve(&mut self, additional: usize) {
        self.buf.reserve(additional);
    }

    pub fn zeroize(&mut self) {
        self.buf.zeroize();
    }

    pub fn nest(&mut self, tag: u8, contents: impl FnOnce(&mut Writer)) {
        self.buf.push(tag);
        self.buf.push(0);
        let start = self.buf.len();
        contents(self);
        self.close(start);
    }

    fn close(&mut self, start: usize) {
        let len = self.buf.len() - start;
        match u8::try_from(len) {
            Ok(short) if short < LONG_FORM => {
                if let Some(slot) = self.buf.get_mut(start - 1) {
                    *slot = short;
                }
            }
            _ => {
                let octets = len.to_be_bytes();
                let significant = Writer::significant(&octets);
                if let Some(slot) = self.buf.get_mut(start - 1) {
                    *slot = LONG_FORM | significant.len() as u8;
                }
                self.buf.splice(start..start, significant.iter().copied());
            }
        }
    }

    fn push_length(&mut self, len: usize) {
        match u8::try_from(len) {
            Ok(short) if short < LONG_FORM => self.buf.push(short),
            _ => {
                let octets = len.to_be_bytes();
                let significant = Writer::significant(&octets);
                self.buf.push(LONG_FORM | significant.len() as u8);
                self.buf.extend_from_slice(significant);
            }
        }
    }

    fn significant(octets: &[u8]) -> &[u8] {
        let skip = octets.iter().take_while(|&&b| b == 0).count();
        match octets.get(skip..) {
            Some([]) | None => &[0],
            Some(rest) => rest,
        }
    }

    pub fn octets(&mut self, tag: u8, value: &[u8]) {
        self.buf.push(tag);
        self.push_length(value.len());
        self.buf.extend_from_slice(value);
    }

    pub fn unsigned(&mut self, tag: u8, value: u32) {
        let octets = value.to_be_bytes();
        let significant = Writer::significant(&octets);
        let pad = significant.first().is_some_and(|&b| b & 0x80 != 0);
        self.buf.push(tag);
        self.buf.push(significant.len() as u8 + u8::from(pad));
        if pad {
            self.buf.push(0);
        }
        self.buf.extend_from_slice(significant);
    }

    pub fn boolean(&mut self, tag: u8, value: bool) {
        self.buf
            .extend_from_slice(&[tag, 1, if value { 0xFF } else { 0x00 }]);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/ldap/ber/tests.rs"]
mod tests;
