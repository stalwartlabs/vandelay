/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::knobs::Percent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Directory,
    Account,
    Message,
    Epoch,
    Settings,
    Groupware,
    Dkim,
    Faults,
}

impl Stream {
    const fn tag(self) -> u8 {
        match self {
            Stream::Directory => 1,
            Stream::Account => 2,
            Stream::Message => 3,
            Stream::Epoch => 4,
            Stream::Settings => 5,
            Stream::Groupware => 6,
            Stream::Dkim => 7,
            Stream::Faults => 8,
        }
    }
}

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64, stream: Stream, keys: &[u64]) -> Rng {
        let digest = digest(seed, stream, keys);
        let state = digest
            .as_bytes()
            .first_chunk::<8>()
            .map_or(0, |bytes| u64::from_le_bytes(*bytes));
        Rng(state)
    }

    pub fn bytes32(seed: u64, stream: Stream, keys: &[u64]) -> [u8; 32] {
        *digest(seed, stream, keys).as_bytes()
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            return 0;
        }
        let wide = u128::from(self.next_u64()) * u128::from(bound);
        u64::try_from(wide >> 64).unwrap_or(0)
    }

    pub fn index(&mut self, len: usize) -> usize {
        usize::try_from(self.below(len as u64)).unwrap_or(0)
    }

    pub fn between(&mut self, min: u64, max: u64) -> u64 {
        min + self.below(max.saturating_sub(min).saturating_add(1))
    }

    pub fn chance(&mut self, percent: Percent) -> bool {
        self.below(100) < u64::from(percent.get())
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        items.get(self.index(items.len()))
    }

    pub fn fill(&mut self, out: &mut [u8]) {
        let (chunks, rest) = out.as_chunks_mut::<8>();
        for chunk in chunks {
            *chunk = self.next_u64().to_le_bytes();
        }
        if rest.is_empty() {
            return;
        }
        let last = self.next_u64().to_le_bytes();
        for (byte, value) in rest.iter_mut().zip(last) {
            *byte = value;
        }
    }
}

fn digest(seed: u64, stream: Stream, keys: &[u64]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&seed.to_le_bytes());
    hasher.update(&[stream.tag()]);
    for key in keys {
        hasher.update(&key.to_le_bytes());
    }
    hasher.finalize()
}
