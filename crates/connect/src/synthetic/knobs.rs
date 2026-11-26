/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};

use super::rng::Rng;

const MAX_BUCKETS: u32 = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KnobError {
    #[error("a percentage is at most 100, not {0}")]
    Percent(u8),
    #[error("min {min}, mean {mean} and max {max} must satisfy min <= mean <= max")]
    Order { min: u64, mean: u64, max: u64 },
    #[error("min is at least {floor}, not {value}")]
    TooSmall { value: u64, floor: u64 },
    #[error("folders need 1 <= min <= max and a depth of at least 1")]
    Folders,
    #[error("{what} is at most {limit}, not {value}")]
    TooLarge {
        what: &'static str,
        value: u64,
        limit: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Percent(u8);

impl Percent {
    pub const ZERO: Percent = Percent(0);

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Percent {
    type Error = KnobError;

    fn try_from(value: u8) -> Result<Percent, KnobError> {
        if value > 100 {
            return Err(KnobError::Percent(value));
        }
        Ok(Percent(value))
    }
}

impl From<Percent> for u8 {
    fn from(percent: Percent) -> u8 {
        percent.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkewFields {
    pub min: u64,
    pub max: u64,
    pub mean: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SkewFields", into = "SkewFields")]
pub struct Skew<const FLOOR: u64, const LIMIT: u64> {
    fields: SkewFields,
    base: u64,
    buckets: u32,
}

impl<const FLOOR: u64, const LIMIT: u64> TryFrom<SkewFields> for Skew<FLOOR, LIMIT> {
    type Error = KnobError;

    fn try_from(fields: SkewFields) -> Result<Skew<FLOOR, LIMIT>, KnobError> {
        let SkewFields { min, max, mean } = fields;
        if max > LIMIT {
            return Err(KnobError::TooLarge {
                what: "max",
                value: max,
                limit: LIMIT,
            });
        }
        if min < FLOOR {
            return Err(KnobError::TooSmall {
                value: min,
                floor: FLOOR,
            });
        }
        if min > mean || mean > max {
            return Err(KnobError::Order { min, mean, max });
        }
        let span = max - min;
        let target = (mean - min) as f64;
        let mut best = (0u64, 0u32, f64::INFINITY);
        for buckets in 1..=MAX_BUCKETS {
            let base = span / ((1u64 << buckets) - 1);
            if base == 0 {
                break;
            }
            let distance = (expected(base, buckets) - target).abs();
            if distance < best.2 {
                best = (base, buckets, distance);
            }
        }
        Ok(Skew {
            fields,
            base: best.0,
            buckets: best.1,
        })
    }
}

impl<const FLOOR: u64, const LIMIT: u64> Skew<FLOOR, LIMIT> {
    pub const fn min(&self) -> u64 {
        self.fields.min
    }

    pub const fn max(&self) -> u64 {
        self.fields.max
    }

    pub fn draw(&self, rng: &mut Rng) -> u64 {
        if self.buckets == 0 {
            return self.fields.min;
        }
        let mut bucket = 0;
        while bucket + 1 < self.buckets && rng.below(2) == 1 {
            bucket += 1;
        }
        let width = self.base << bucket;
        let offset = self.base * ((1u64 << bucket) - 1) + rng.below(width);
        self.fields.min.saturating_add(offset).min(self.fields.max)
    }
}

fn expected(base: u64, buckets: u32) -> f64 {
    let base = base as f64;
    let mut total = 0.0;
    let mut probability = 1.0;
    for bucket in 0..buckets {
        let share = if bucket + 1 == buckets {
            probability
        } else {
            probability / 2.0
        };
        let scale = (1u64 << bucket) as f64;
        total += share * base * (1.5 * scale - 1.0);
        probability -= share;
    }
    total
}

impl<const FLOOR: u64, const LIMIT: u64> From<Skew<FLOOR, LIMIT>> for SkewFields {
    fn from(skew: Skew<FLOOR, LIMIT>) -> SkewFields {
        skew.fields
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "FolderFields", into = "FolderFields")]
pub struct Folders {
    pub min: u32,
    pub max: u32,
    pub depth: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderFields {
    min: u32,
    max: u32,
    depth: u32,
}

pub const MAX_FOLDERS: u32 = 1000;

impl TryFrom<FolderFields> for Folders {
    type Error = KnobError;

    fn try_from(fields: FolderFields) -> Result<Folders, KnobError> {
        let FolderFields { min, max, depth } = fields;
        if min == 0 || min > max || depth == 0 {
            return Err(KnobError::Folders);
        }
        if max > MAX_FOLDERS {
            return Err(KnobError::TooLarge {
                what: "folders.max",
                value: max.into(),
                limit: MAX_FOLDERS.into(),
            });
        }
        Ok(Folders { min, max, depth })
    }
}

impl From<Folders> for FolderFields {
    fn from(folders: Folders) -> FolderFields {
        FolderFields {
            min: folders.min,
            max: folders.max,
            depth: folders.depth,
        }
    }
}
