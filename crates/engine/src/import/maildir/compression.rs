/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::io::{self, Read};

use bzip2::read::MultiBzDecoder;
use flate2::read::MultiGzDecoder;
use lz4_flex::block;

const MAX_MESSAGE_SIZE: usize = 512 * 1024 * 1024;
const LZ4_MAGIC: &[u8] = b"Dovecot-LZ4\x0d\x2a\x9b\xc5";
const LZ4_MAX_CHUNK: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Compression {
    Gzip,
    Bzip2,
    Zstd,
    Lz4,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DecompressError {
    #[error("{0}")]
    Corrupt(#[from] io::Error),
    #[error("{0}")]
    Lz4Block(#[from] block::DecompressError),
    #[error("truncated")]
    Truncated,
    #[error("invalid chunk size {0}")]
    ChunkSize(u32),
    #[error("larger than {} MB when decompressed", MAX_MESSAGE_SIZE / (1024 * 1024))]
    TooLarge,
}

impl Compression {
    pub fn detect(stored: &[u8]) -> Option<Compression> {
        match stored {
            [0x1f, 0x8b, ..] => Some(Compression::Gzip),
            [b'B', b'Z', b'h', b'1'..=b'9', ..] => Some(Compression::Bzip2),
            [0x28, 0xb5, 0x2f, 0xfd, ..] => Some(Compression::Zstd),
            _ if stored.starts_with(LZ4_MAGIC) => Some(Compression::Lz4),
            _ => None,
        }
    }

    pub fn decompress(self, stored: &[u8]) -> Result<Vec<u8>, DecompressError> {
        match self {
            Compression::Gzip => Self::read_all(MultiGzDecoder::new(stored), stored.len()),
            Compression::Bzip2 => Self::read_all(MultiBzDecoder::new(stored), stored.len()),
            Compression::Zstd => Self::read_all(zstd::Decoder::with_buffer(stored)?, stored.len()),
            Compression::Lz4 => Self::lz4_chunks(stored),
        }
    }

    fn read_all(decoder: impl Read, stored_len: usize) -> Result<Vec<u8>, DecompressError> {
        let mut message = Vec::with_capacity(stored_len.saturating_mul(2).min(MAX_MESSAGE_SIZE));
        decoder
            .take(MAX_MESSAGE_SIZE as u64 + 1)
            .read_to_end(&mut message)?;
        if message.len() > MAX_MESSAGE_SIZE {
            return Err(DecompressError::TooLarge);
        }
        Ok(message)
    }

    fn lz4_chunks(stored: &[u8]) -> Result<Vec<u8>, DecompressError> {
        let (max_chunk, mut rest) = stored
            .strip_prefix(LZ4_MAGIC)
            .and_then(|header| header.split_first_chunk::<4>())
            .ok_or(DecompressError::Truncated)?;
        let mut chunk = vec![0; Self::lz4_chunk_size(max_chunk)?];
        let mut message = Vec::with_capacity(stored.len().saturating_mul(2).min(MAX_MESSAGE_SIZE));
        while !rest.is_empty() {
            let (size, tail) = rest
                .split_first_chunk::<4>()
                .ok_or(DecompressError::Truncated)?;
            let (compressed, tail) = tail
                .split_at_checked(Self::lz4_chunk_size(size)?)
                .ok_or(DecompressError::Truncated)?;
            let written = block::decompress_into(compressed, &mut chunk)?;
            if message.len() + written > MAX_MESSAGE_SIZE {
                return Err(DecompressError::TooLarge);
            }
            message.extend_from_slice(chunk.get(..written).unwrap_or_default());
            rest = tail;
        }
        Ok(message)
    }

    fn lz4_chunk_size(prefix: &[u8; 4]) -> Result<usize, DecompressError> {
        let size = u32::from_be_bytes(*prefix);
        match usize::try_from(size) {
            Ok(len @ 1..=LZ4_MAX_CHUNK) => Ok(len),
            _ => Err(DecompressError::ChunkSize(size)),
        }
    }
}

impl fmt::Display for Compression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Compression::Gzip => "gzip",
            Compression::Bzip2 => "bzip2",
            Compression::Zstd => "zstd",
            Compression::Lz4 => "lz4",
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/maildir/compression/tests.rs"]
mod tests;
