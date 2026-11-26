/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::num::NonZeroU16;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::PlanValueError;
use super::value::{Retired, Span, keyword_enum, nonzero, string_serde};

pub const HOLD_LOGINS_DEFAULT: Span = Span::from_secs(300);
pub const HOLD_LOGINS_MAX: Span = Span::from_secs(600);
const MAX_DELTA_AGE_DEFAULT: Span = Span::from_secs(3600);
const PARALLEL_ACCOUNTS_DEFAULT: NonZeroU16 = nonzero(4);
const MANUAL: &str = "manual";

string_serde!(CutoverMode, DeltaSchedule);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CutoverPlan {
    #[serde(default)]
    pub mode: CutoverMode,
    #[serde(default)]
    pub auto_switch: bool,
    #[serde(default = "hold_logins_default")]
    pub hold_logins: Span,
    #[serde(default, skip_serializing)]
    pub max_unmapped: Retired,
    #[serde(default = "max_delta_age_default")]
    pub max_delta_age: Span,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep_lead: Option<Span>,
    #[serde(default = "parallel_accounts_default")]
    pub parallel_accounts: NonZeroU16,
    #[serde(default)]
    pub deltas: DeltaSchedule,
    #[serde(default)]
    pub catch_up: DeltaSchedule,
}

const fn hold_logins_default() -> Span {
    HOLD_LOGINS_DEFAULT
}

const fn max_delta_age_default() -> Span {
    MAX_DELTA_AGE_DEFAULT
}

const fn parallel_accounts_default() -> NonZeroU16 {
    PARALLEL_ACCOUNTS_DEFAULT
}

impl Default for CutoverPlan {
    fn default() -> CutoverPlan {
        CutoverPlan {
            mode: CutoverMode::default(),
            auto_switch: false,
            hold_logins: HOLD_LOGINS_DEFAULT,
            max_unmapped: Retired::default(),
            max_delta_age: MAX_DELTA_AGE_DEFAULT,
            sweep_lead: None,
            parallel_accounts: PARALLEL_ACCOUNTS_DEFAULT,
            deltas: DeltaSchedule::Manual,
            catch_up: DeltaSchedule::Manual,
        }
    }
}

keyword_enum!(CutoverMode, CutoverMode, default None,
    Proxy => "proxy",
    Domain => "domain",
    None => "none",
);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DeltaSchedule {
    #[default]
    Manual,
    Every(Span),
}

impl FromStr for DeltaSchedule {
    type Err = PlanValueError;

    fn from_str(s: &str) -> Result<DeltaSchedule, PlanValueError> {
        if s == MANUAL {
            return Ok(DeltaSchedule::Manual);
        }
        match s.parse::<Span>() {
            Ok(span) if span.secs() > 0 => Ok(DeltaSchedule::Every(span)),
            _ => Err(PlanValueError::DeltaSchedule(s.into())),
        }
    }
}

impl fmt::Display for DeltaSchedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeltaSchedule::Manual => f.write_str(MANUAL),
            DeltaSchedule::Every(span) => span.fmt(f),
        }
    }
}
