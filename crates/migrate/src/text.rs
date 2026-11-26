/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Display, Write};

pub struct ExactText(usize);

impl Write for ExactText {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0 += text.len();
        Ok(())
    }
}

impl ExactText {
    pub fn boxed(value: &impl Display) -> Box<str> {
        ExactText::boxed_dyn(value)
    }

    fn boxed_dyn(value: &dyn Display) -> Box<str> {
        let mut measured = ExactText(0);
        let _ = write!(measured, "{value}");
        let mut text = String::with_capacity(measured.0);
        let _ = write!(text, "{value}");
        text.into_boxed_str()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/migrate/src/text/tests.rs"]
mod tests;
