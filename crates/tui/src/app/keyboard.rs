/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::time::{Duration, Instant};

pub(super) const SETTLE: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Keyboard {
    #[default]
    Open,
    Undrawn,
    Unsettled,
    Settling(Instant),
}

impl Keyboard {
    pub(super) fn until_drawn(&mut self, now: Instant) {
        *self = match *self {
            Keyboard::Open | Keyboard::Undrawn => Keyboard::Undrawn,
            Keyboard::Settling(until) if until <= now => Keyboard::Undrawn,
            Keyboard::Unsettled | Keyboard::Settling(_) => Keyboard::Unsettled,
        };
    }

    pub(super) fn until_settled(&mut self) {
        *self = Keyboard::Unsettled;
    }

    pub(super) fn drawn(&mut self, now: Instant) {
        *self = match *self {
            Keyboard::Undrawn => Keyboard::Open,
            Keyboard::Unsettled => Keyboard::Settling(now + SETTLE),
            keyboard => keyboard,
        };
    }

    pub(super) fn takes(&mut self, now: Instant) -> bool {
        match *self {
            Keyboard::Open => true,
            Keyboard::Undrawn | Keyboard::Unsettled => false,
            Keyboard::Settling(until) if now < until => {
                *self = Keyboard::Settling(now + SETTLE);
                false
            }
            Keyboard::Settling(_) => {
                *self = Keyboard::Open;
                true
            }
        }
    }
}
