/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::str;

use mail_parser::{HeaderForm, HeaderValue};

use crate::imap::automap::Automap;
use crate::sync::keywords::Keywords;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelClassification {
    pub mailboxes: Vec<String>,
    pub keywords: Keywords,
    pub opened_won_over_unread: bool,
}

pub struct GmailLabels;

impl GmailLabels {
    pub fn parse(value: &str) -> Vec<String> {
        GmailLabels::decode_encoded_words(value)
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect()
    }

    pub fn header(bytes: &[u8]) -> Option<String> {
        let mut lines = bytes
            .split(|&b| b == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
            .take_while(|line| !line.is_empty());
        let value = lines.find_map(|line| {
            let mut parts = line.splitn(2, |&b| b == b':');
            parts
                .next()
                .filter(|name| name.eq_ignore_ascii_case(b"X-Gmail-Labels"))?;
            parts.next()
        })?;
        let mut labels = str::from_utf8(value).unwrap_or("").trim().to_owned();
        for line in lines.take_while(|line| matches!(line, [b' ' | b'\t', ..])) {
            let extra = str::from_utf8(line).unwrap_or("").trim_start();
            if !extra.is_empty() {
                labels.push(' ');
                labels.push_str(extra);
            }
        }
        Some(labels)
    }

    fn decode_encoded_words(value: &str) -> Cow<'_, str> {
        if !value.contains("=?") {
            return Cow::Borrowed(value);
        }
        match HeaderForm::Text.parse(value.as_bytes()).value() {
            HeaderValue::Text(text) => Cow::Owned(text.to_owned()),
            _ => Cow::Borrowed(value),
        }
    }
}

pub type Role = &'static str;
pub const TRASH: Role = "trash";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelLanguage {
    English,
    Portuguese,
    Unrecognised,
}

impl LabelLanguage {
    pub fn regional_trash(self) -> Option<&'static str> {
        match self {
            LabelLanguage::English => Some("Bin"),
            LabelLanguage::Portuguese | LabelLanguage::Unrecognised => None,
        }
    }

    pub fn role(
        self,
        path: &str,
        automap: Automap,
        own_mailbox: impl Fn(&str) -> bool,
    ) -> Option<Role> {
        if automap == Automap::Disabled || path.contains('/') {
            return None;
        }
        match self {
            LabelLanguage::English => hashify::map!(path.as_bytes(), Role,
                "Inbox" => "inbox",
                "Sent" => "sent",
                "Drafts" => "drafts",
                "Trash" => "trash",
                "Spam" => "junk",
                "Archive" => "archive",
            ),
            LabelLanguage::Portuguese => hashify::map!(path.as_bytes(), Role,
                "Caixa de entrada" => "inbox",
                "Enviado" => "sent",
                "Rascunhos" => "drafts",
                "Lixeira" => "trash",
                "Spam" => "junk",
                "Arquivada" => "archive",
            ),
            LabelLanguage::Unrecognised => None,
        }
        .copied()
        .filter(|&role| role != TRASH || !self.regional_trash().is_some_and(own_mailbox))
    }

    fn system_label(self, token: &str) -> Option<SystemLabel> {
        match self {
            LabelLanguage::English | LabelLanguage::Unrecognised => hashify::map!(
                token.as_bytes(),
                SystemLabel,
                "Starred" => SystemLabel::Starred,
                "Important" => SystemLabel::Important,
                "Opened" => SystemLabel::Opened,
                "Unread" => SystemLabel::Unread,
                "Archived" => SystemLabel::Mailbox("Archive"),
                "Category Personal" => SystemLabel::Category,
                "Category Promotions" => SystemLabel::Category,
                "Category Social" => SystemLabel::Category,
                "Category Updates" => SystemLabel::Category,
                "Category Forums" => SystemLabel::Category,
            ),
            LabelLanguage::Portuguese => hashify::map!(
                token.as_bytes(),
                SystemLabel,
                "Com estrela" => SystemLabel::Starred,
                "Importante" => SystemLabel::Important,
                "Aberto" => SystemLabel::Opened,
                "Não lidas" => SystemLabel::Unread,
                "Categoria: pessoal" => SystemLabel::Category,
                "Categoria: promoções" => SystemLabel::Category,
                "Categoria: social" => SystemLabel::Category,
                "Categoria: atualizações" => SystemLabel::Category,
                "Categoria: fóruns" => SystemLabel::Category,
            ),
        }
        .copied()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum EnglishEvidence {
    #[default]
    Unseen,
    Inbox,
    SystemLabel,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum PortugueseEvidence {
    #[default]
    Unseen,
    SystemLabel,
    Inbox,
}

#[derive(Debug, Clone, Copy)]
enum Marker {
    English(EnglishEvidence),
    Portuguese(PortugueseEvidence),
}

impl Marker {
    fn parse(token: &str) -> Option<Marker> {
        hashify::map!(
            token.as_bytes(),
            Marker,
            "Inbox" => Marker::English(EnglishEvidence::Inbox),
            "Opened" => Marker::English(EnglishEvidence::SystemLabel),
            "Unread" => Marker::English(EnglishEvidence::SystemLabel),
            "Caixa de entrada" => Marker::Portuguese(PortugueseEvidence::Inbox),
            "Aberto" => Marker::Portuguese(PortugueseEvidence::SystemLabel),
            "Não lidas" => Marker::Portuguese(PortugueseEvidence::SystemLabel),
        )
        .copied()
    }
}

#[derive(Debug, Default)]
pub struct LanguageMarkers {
    english: EnglishEvidence,
    portuguese: PortugueseEvidence,
}

impl LanguageMarkers {
    pub fn observe(&mut self, message: &[u8]) {
        if self.settled() {
            return;
        }
        let Some(value) = GmailLabels::header(message) else {
            return;
        };
        for token in GmailLabels::decode_encoded_words(&value).split(',') {
            match Marker::parse(token.trim()) {
                Some(Marker::English(seen)) => self.english = self.english.max(seen),
                Some(Marker::Portuguese(seen)) => self.portuguese = self.portuguese.max(seen),
                None => {}
            }
        }
    }

    pub fn settled(&self) -> bool {
        self.english == EnglishEvidence::SystemLabel
    }

    pub fn language(&self) -> LabelLanguage {
        match (self.english, self.portuguese) {
            (EnglishEvidence::SystemLabel, PortugueseEvidence::Unseen) => LabelLanguage::English,
            (EnglishEvidence::Unseen, PortugueseEvidence::Inbox) => LabelLanguage::Portuguese,
            _ => LabelLanguage::Unrecognised,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum SystemLabel {
    Starred,
    Important,
    Opened,
    Unread,
    Category,
    Mailbox(&'static str),
}

impl SystemLabel {
    fn parse(
        token: &str,
        language: LabelLanguage,
        own_mailbox: &impl Fn(&str) -> bool,
    ) -> Option<SystemLabel> {
        language.system_label(token).filter(|_| !own_mailbox(token))
    }
}

impl LabelClassification {
    pub fn classify(
        tokens: &[String],
        language: LabelLanguage,
        own_mailbox: impl Fn(&str) -> bool,
    ) -> LabelClassification {
        let mut mailboxes: Vec<String> = Vec::new();
        let mut keywords = Keywords::new();
        let mut had_opened = false;
        let mut had_unread = false;

        for tok in tokens {
            let mailbox = match SystemLabel::parse(tok, language, &own_mailbox) {
                Some(SystemLabel::Category) => continue,
                Some(SystemLabel::Starred) => {
                    keywords.push("$flagged");
                    continue;
                }
                Some(SystemLabel::Important) => {
                    keywords.push("$important");
                    continue;
                }
                Some(SystemLabel::Opened) => {
                    had_opened = true;
                    continue;
                }
                Some(SystemLabel::Unread) => {
                    had_unread = true;
                    continue;
                }
                Some(SystemLabel::Mailbox(name)) => name,
                None => tok.as_str(),
            };
            if !mailboxes.iter().any(|m| m == mailbox) {
                mailboxes.push(mailbox.to_owned());
            }
        }

        if had_opened || (!had_unread && !tokens.is_empty()) {
            keywords.push("$seen");
        }
        keywords.sort();

        LabelClassification {
            mailboxes,
            keywords,
            opened_won_over_unread: had_opened && had_unread,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/takeout/labels/tests.rs"]
mod tests;
