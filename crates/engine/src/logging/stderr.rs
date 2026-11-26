/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Display};
use std::io::{self, Write};

use super::event::LogLevel;
use super::{Severity, Styled};

pub(super) fn line(styled: Styled, level: LogLevel, args: fmt::Arguments<'_>) {
    let mut err = io::stderr().lock();
    let _ = match level.severity() {
        Some(severity) => writeln!(err, "{} {args}", styled.severity(severity)),
        None => writeln!(err, "{args}"),
    };
}

pub(super) fn block(text: impl Display) {
    let _ = writeln!(io::stderr().lock(), "{text}");
}

impl LogLevel {
    fn severity(self) -> Option<Severity> {
        match self {
            LogLevel::Note => Some(Severity::Note),
            LogLevel::Warn => Some(Severity::Warning),
            LogLevel::Error => Some(Severity::Error),
            LogLevel::Info | LogLevel::Progress | LogLevel::Notice | LogLevel::Wire => None,
        }
    }
}
