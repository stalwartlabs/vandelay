/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use mail_parser::decoders::html::html_to_text;
use serde::{Deserialize, Serialize};

pub const TYPE_NAME: &str = "VacationResponse";

pub const SINGLETON_ID: &str = "singleton";

pub const RESERVED_SCRIPT_NAME: &str = "vacation";

pub const MAX_SUBJECT_BYTES: usize = 511;

pub const MAX_BODY_BYTES: usize = 2047;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VacationResponse {
    #[serde(default)]
    pub is_enabled: bool,

    #[serde(default)]
    pub from_date: Option<String>,

    #[serde(default)]
    pub to_date: Option<String>,

    #[serde(default)]
    pub subject: Option<String>,

    #[serde(default)]
    pub text_body: Option<String>,

    #[serde(default)]
    pub html_body: Option<String>,
}

impl VacationResponse {
    pub fn is_unset(&self) -> bool {
        !self.is_enabled
            && self.from_date.is_none()
            && self.to_date.is_none()
            && self.subject.is_none()
            && self.text_body.is_none()
            && self.html_body.is_none()
    }

    pub fn is_reserved_script_name(name: &str) -> bool {
        name.eq_ignore_ascii_case(RESERVED_SCRIPT_NAME)
    }

    pub fn target_fit(&self) -> TargetFit {
        let oversized = Oversized {
            subject: over(self.subject.as_deref(), MAX_SUBJECT_BYTES),
            text_body: over(self.text_body.as_deref(), MAX_BODY_BYTES),
            html_body: over(self.html_body.as_deref(), MAX_BODY_BYTES),
        };
        if oversized == Oversized::default() {
            return TargetFit::Fits;
        }
        let body_kept = [self.text_body.as_deref(), self.html_body.as_deref()]
            .into_iter()
            .flatten()
            .any(|body| body.len() <= MAX_BODY_BYTES);
        if body_kept || (oversized.text_body.is_none() && oversized.html_body.is_none()) {
            return TargetFit::Trimmed(oversized);
        }
        match self.html_body.as_deref().map(html_to_text) {
            Some(text) if text.len() <= MAX_BODY_BYTES && !text.trim().is_empty() => {
                TargetFit::TextFromHtml(oversized, text)
            }
            _ => TargetFit::Dropped(oversized),
        }
    }

    pub fn fit_to_target(&mut self, fit: TargetFit) {
        match fit {
            TargetFit::Fits => {}
            TargetFit::Trimmed(oversized) => self.drop_oversized(oversized),
            TargetFit::TextFromHtml(oversized, text) => {
                self.drop_oversized(oversized);
                self.text_body = Some(text);
            }
            TargetFit::Dropped(_) => *self = VacationResponse::default(),
        }
    }

    fn drop_oversized(&mut self, oversized: Oversized) {
        if oversized.subject.is_some() {
            self.subject = None;
        }
        if oversized.text_body.is_some() {
            self.text_body = None;
        }
        if oversized.html_body.is_some() {
            self.html_body = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetFit {
    Fits,
    Trimmed(Oversized),
    TextFromHtml(Oversized, String),
    Dropped(Oversized),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Oversized {
    pub subject: Option<usize>,
    pub text_body: Option<usize>,
    pub html_body: Option<usize>,
}

impl fmt::Display for Oversized {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fields = [
            ("subject", self.subject, MAX_SUBJECT_BYTES),
            ("text body", self.text_body, MAX_BODY_BYTES),
            ("HTML body", self.html_body, MAX_BODY_BYTES),
        ];
        let mut separator = "";
        for (name, len, limit) in fields {
            if let Some(len) = len {
                write!(
                    f,
                    "{separator}the {name} ({len} bytes, Stalwart takes at most {limit})"
                )?;
                separator = ", ";
            }
        }
        Ok(())
    }
}

fn over(value: Option<&str>, limit: usize) -> Option<usize> {
    value.map(str::len).filter(|&len| len > limit)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/jmap/wire/vacation_response/tests.rs"]
mod tests;
