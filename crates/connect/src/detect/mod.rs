/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::SystemId;

pub mod autoconfig;
pub mod autodiscover;
pub mod classify;
pub mod dns;
pub mod greeting;
pub mod http;
pub mod report;
pub mod run;

use classify::Hint;
pub use report::{DetectedField, Detection, FieldValue, Outcome, ProbeLine, Query, Side};
pub use run::{Detector, Endpoints, WebBase, run};

const MAX_DETAIL_CHARS: usize = 200;
const MAX_DETAIL_BYTES: usize = MAX_DETAIL_CHARS * 4;
const TRUNCATED: char = '\u{2026}';
const MAX_XML_TEXT: usize = 2048;
const LOOKUP_FAILED: &str = "failed to lookup address information:";
const UNRESOLVED: &str = "the host name could not be resolved";

macro_rules! listed_enum {
    ($(#[$meta:meta])* pub enum $name:ident { $($variant:ident,)* }) => {
        $(#[$meta])*
        pub enum $name {
            $($variant,)*
        }

        impl $name {
            pub const ALL: &[$name] = &[$($name::$variant,)*];
        }
    };
}

listed_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum Probe {
        Mx,
        Srv,
        Spf,
        Autoconfig,
        Autodiscover,
        WellKnownJmap,
        WellKnownCaldav,
        ImapGreeting,
        SieveImplementation,
        WellKnownCarddav,
        HttpFingerprint,
        MicrosoftRealm,
        MigrationProxy,
        SmtpGreeting,
    }
}

listed_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum Confidence {
        Low,
        Medium,
        High,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("{target}: {error}")]
    Transport { target: Box<str>, error: Box<str> },

    #[error("{0}: cannot build the probe URL")]
    Url(Box<str>),

    #[error("{target}: no answer within {seconds} s")]
    Deadline { target: Box<str>, seconds: u64 },

    #[error("cancelled")]
    Cancelled,
}

pub struct ProbeReason<'a>(&'a ProbeError);

impl ProbeError {
    fn transport(target: &str, error: impl fmt::Display) -> ProbeError {
        let text = error.to_string();
        let error = match text.split_once(LOOKUP_FAILED) {
            Some((_, detail)) => format!("{UNRESOLVED} ({})", detail.trim_start()),
            None => text,
        };
        ProbeError::Transport {
            target: target.into(),
            error: error.into(),
        }
    }

    pub const fn reason(&self) -> ProbeReason<'_> {
        ProbeReason(self)
    }
}

impl fmt::Display for ProbeReason<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            ProbeError::Transport { error, .. } => f.write_str(error),
            ProbeError::Url(_) => f.write_str("cannot build the probe URL"),
            ProbeError::Deadline { seconds, .. } => write!(f, "no answer within {seconds} s"),
            ProbeError::Cancelled => f.write_str("cancelled"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detected<T> {
    pub value: T,
    pub probe: Probe,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub probe: Probe,
    pub detail: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemGuess {
    pub system: SystemId,
    pub confidence: Confidence,
    pub evidence: Vec<Evidence>,
}

impl Evidence {
    pub fn new(probe: Probe, detail: &str) -> Evidence {
        Evidence {
            probe,
            detail: sanitised(detail),
        }
    }
}

fn sanitised(detail: &str) -> Box<str> {
    let mut text = String::with_capacity(detail.len().min(MAX_DETAIL_BYTES));
    for (count, c) in detail.chars().enumerate() {
        if count == MAX_DETAIL_CHARS {
            text.push(TRUNCATED);
            break;
        }
        text.push(match c.is_control() || is_bidi_control(c) {
            true => char::REPLACEMENT_CHARACTER,
            false => c,
        });
    }
    text.into_boxed_str()
}

fn push_capped(text: &mut String, chunk: &str) -> bool {
    let fits = text.len() + chunk.len() <= MAX_XML_TEXT;
    if fits {
        text.push_str(chunk);
    }
    fits
}

const fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

impl Confidence {
    fn raised(self) -> Confidence {
        match self {
            Confidence::Low => Confidence::Medium,
            Confidence::Medium | Confidence::High => Confidence::High,
        }
    }
}

impl SystemId {
    pub const fn runs_dovecot(self) -> bool {
        matches!(
            self,
            SystemId::Mailcow
                | SystemId::MailInABox
                | SystemId::DockerMailserver
                | SystemId::Mailu
                | SystemId::IRedMail
                | SystemId::Modoboa
        )
    }
}

impl SystemGuess {
    pub fn conclude(hints: impl IntoIterator<Item = Hint>) -> Option<SystemGuess> {
        let mut guesses: Vec<SystemGuess> = Vec::new();
        for hint in hints {
            match guesses.iter_mut().find(|guess| guess.system == hint.system) {
                Some(guess) => guess.add(hint),
                None => guesses.push(SystemGuess {
                    system: hint.system,
                    confidence: hint.confidence,
                    evidence: vec![hint.evidence],
                }),
            }
        }
        let dovecot = guesses
            .iter()
            .position(|guess| guess.system == SystemId::Dovecot)
            .map(|index| guesses.swap_remove(index));
        let best = guesses.into_iter().max_by_key(SystemGuess::rank);
        let Some(dovecot) = dovecot else {
            return best;
        };
        match best {
            Some(mut product) if product.system.runs_dovecot() => {
                product.confidence = product.confidence.max(dovecot.confidence);
                product.evidence.extend(dovecot.evidence);
                Some(product)
            }
            Some(other) if other.rank() >= dovecot.rank() => Some(other),
            _ => Some(dovecot),
        }
    }

    fn rank(&self) -> (Confidence, usize) {
        (self.confidence, self.evidence.len())
    }

    fn add(&mut self, hint: Hint) {
        let independent = self
            .evidence
            .iter()
            .all(|evidence| evidence.probe != hint.evidence.probe);
        let (low, high) = match self.confidence <= hint.confidence {
            true => (self.confidence, hint.confidence),
            false => (hint.confidence, self.confidence),
        };
        self.confidence = match independent && (low == high || low >= Confidence::Medium) {
            true => high.raised(),
            false => high,
        };
        self.evidence.push(hint.evidence);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/detect/tests.rs"]
mod tests;
