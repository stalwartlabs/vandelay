/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};

use serde::Deserialize;

use crate::archive::Store;
use crate::archive::sources::SourceKind;
use crate::error::Error;
use crate::import::imap::gmail_archive_folder;
use crate::sync::RunMode;
use crate::types::ObjectType;

use super::wire::{Action, AddressField, AddressOp, Condition, Placement, TextField, TextOp};
use super::{Converted, Draft, LossReason, MAX_KILOBYTES, MailboxIndex, RuleCaps, values};

const KIB: u64 = 1024;
const MIB: u64 = KIB * KIB;
const IMPORTANT: &str = "$important";
const UNNAMED: &str = "Gmail filter";
const GMAIL_USER_KEY: &str = "/";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GmailFilter {
    pub id: Box<str>,
    pub criteria: GmailCriteria,
    pub action: GmailAction,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GmailCriteria {
    pub from: Option<Box<str>>,
    pub to: Option<Box<str>>,
    pub subject: Option<Box<str>>,
    pub query: Option<Box<str>>,
    pub negated_query: Option<Box<str>>,
    pub has_attachment: bool,
    pub size: Option<u64>,
    pub size_comparison: Option<SizeComparison>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GmailAction {
    pub add_label_ids: Vec<Box<str>>,
    pub remove_label_ids: Vec<Box<str>>,
    pub forward: Option<Box<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SizeComparison {
    Unspecified,
    Smaller,
    Larger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemLabel {
    Inbox,
    Unread,
    Starred,
    Important,
    Trash,
    Spam,
    Category,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    From,
    To,
    Cc,
    Subject,
    Has,
    Larger,
    Smaller,
    Filename,
}

impl SystemLabel {
    fn of(id: &str) -> Option<SystemLabel> {
        if id.starts_with("CATEGORY_") {
            return Some(SystemLabel::Category);
        }
        hashify::map!(
            id.as_bytes(),
            SystemLabel,
            "INBOX" => SystemLabel::Inbox,
            "UNREAD" => SystemLabel::Unread,
            "STARRED" => SystemLabel::Starred,
            "IMPORTANT" => SystemLabel::Important,
            "TRASH" => SystemLabel::Trash,
            "SPAM" => SystemLabel::Spam,
        )
        .copied()
    }
}

impl Operator {
    fn of(name: &str) -> Option<Operator> {
        hashify::map_ignore_case!(
            name.as_bytes(),
            Operator,
            "from" => Operator::From,
            "to" => Operator::To,
            "cc" => Operator::Cc,
            "subject" => Operator::Subject,
            "has" => Operator::Has,
            "larger" => Operator::Larger,
            "smaller" => Operator::Smaller,
            "filename" => Operator::Filename,
        )
        .copied()
    }
}

impl MailboxIndex {
    pub(super) fn from_gmail(
        store: Store<'_>,
        labels: &[(Box<str>, Box<str>)],
        mode: RunMode,
    ) -> Result<MailboxIndex, Error> {
        let mut index = MailboxIndex::default();
        let sources = store.sources();
        let found = if let Some(source) = sources.single(SourceKind::Gmail)? {
            Some((
                store.gmail_ids(source).all(ObjectType::Mailbox)?,
                GMAIL_USER_KEY,
            ))
        } else if let Some(source) = sources.single(SourceKind::Imap)? {
            Some((store.imap_ids(source).folders()?, ""))
        } else {
            None
        };
        if let Some((folders, prefix)) = found {
            let mut key = String::new();
            for (label, folder) in labels {
                key.clear();
                key.push_str(prefix);
                key.push_str(folder);
                if let Some(local) = folders.get(&key) {
                    index.insert(label.clone(), *local);
                }
            }
            if let Some(local) = gmail_archive_folder(store, &folders)? {
                index.set_archive(local);
            }
        }
        if mode == RunMode::DryRun {
            index.assume_present();
        }
        Ok(index)
    }
}

pub fn convert(
    filters: &[GmailFilter],
    labels: &MailboxIndex,
    names: &[(Box<str>, Box<str>)],
    caps: RuleCaps,
) -> Converted {
    let names = LabelNames(names);
    Converted::from_drafts(
        filters
            .iter()
            .zip(0i64..)
            .map(|(filter, position)| filter.draft(position, labels, names))
            .collect(),
        caps,
    )
}

#[derive(Clone, Copy)]
struct LabelNames<'a>(&'a [(Box<str>, Box<str>)]);

impl<'a> LabelNames<'a> {
    fn name<'n>(self, id: &'n str) -> &'n str
    where
        'a: 'n,
    {
        self.0
            .iter()
            .find(|(label, _)| **label == *id)
            .map_or(id, |(_, name)| name)
    }
}

impl GmailFilter {
    fn draft(&self, position: i64, labels: &MailboxIndex, names: LabelNames<'_>) -> Draft {
        let criteria = &self.criteria;
        let mut draft = Draft::new(&self.id, &criteria.name(), position, true);
        let mut conditions = Vec::new();
        for (field, value) in [
            (AddressField::From, &criteria.from),
            (AddressField::ToOrCc, &criteria.to),
        ] {
            if let Some(value) = value.as_deref() {
                match criterion(field, value) {
                    Ok(condition) => conditions.extend(condition),
                    Err(reason) => draft.drop_rule(reason),
                }
            }
        }
        conditions.extend(
            criteria
                .subject
                .as_deref()
                .and_then(|subject| text(TextField::Subject, subject)),
        );
        if criteria.has_attachment {
            conditions.push(Condition::HasAttachment);
        }
        if let Some(size) = criteria.size {
            match criteria.size_comparison {
                Some(SizeComparison::Larger) => conditions.push(Condition::SizeOver(over(size))),
                Some(SizeComparison::Smaller) => conditions.push(Condition::SizeUnder(under(size))),
                Some(SizeComparison::Unspecified) | None => {
                    draft.drop_rule(LossReason::Condition("size without a comparison"));
                }
            }
        }
        if let Some(query) = &criteria.query {
            match terms(query) {
                Ok(terms) => conditions.extend(terms),
                Err(term) => draft.drop_rule(LossReason::QueryTerm(term)),
            }
        }
        if let Some(negated) = &criteria.negated_query {
            match terms(negated) {
                Ok(mut terms) if terms.len() <= 1 => draft.exceptions.append(&mut terms),
                Ok(_) => draft.drop_rule(LossReason::QueryTerm(negated.clone())),
                Err(term) => draft.drop_rule(LossReason::QueryTerm(term)),
            }
        }
        draft.conditions = conditions;
        self.action.apply_to(labels, names, &mut draft);
        draft
    }
}

impl GmailCriteria {
    fn name(&self) -> String {
        let mut name = String::new();
        let mut part = |args: fmt::Arguments<'_>| {
            if !name.is_empty() {
                name.push(' ');
            }
            let _ = name.write_fmt(args);
        };
        if let Some(from) = &self.from {
            part(format_args!("from:{from}"));
        }
        if let Some(to) = &self.to {
            part(format_args!("to:{to}"));
        }
        if let Some(subject) = &self.subject {
            part(format_args!("subject:{subject}"));
        }
        if self.has_attachment {
            part(format_args!("has:attachment"));
        }
        if let Some(size) = self.size {
            match self.size_comparison {
                Some(SizeComparison::Smaller) => part(format_args!("smaller:{size}")),
                _ => part(format_args!("larger:{size}")),
            }
        }
        if let Some(query) = &self.query {
            part(format_args!("{query}"));
        }
        if let Some(negated) = &self.negated_query {
            part(format_args!("-({negated})"));
        }
        if name.is_empty() {
            name.push_str(UNNAMED);
        }
        name
    }
}

#[derive(Clone, Copy)]
enum Token<'q> {
    Phrase(&'q str),
    Plain(&'q str),
    Operator(&'q str, &'q str),
}

impl<'q> Token<'q> {
    fn raw(self) -> Box<str> {
        match self {
            Token::Phrase(phrase) => format!("\"{phrase}\"").into_boxed_str(),
            Token::Plain(plain) => plain.into(),
            Token::Operator(operator, value) => format!("{operator}:\"{value}\"").into_boxed_str(),
        }
    }

    fn next(input: &'q str) -> (Token<'q>, &'q str) {
        if let Some(quoted) = input.strip_prefix('"') {
            let (phrase, tail) = quoted.split_once('"').unwrap_or((quoted, ""));
            return (Token::Phrase(phrase), tail);
        }
        let (token, tail) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        if token.contains(":\"")
            && let Some((operator, quoted)) = input.split_once(":\"")
        {
            let (value, tail) = quoted.split_once('"').unwrap_or((quoted, ""));
            return (Token::Operator(operator, value), tail);
        }
        match token.split_once(':') {
            Some((operator, value)) => (Token::Operator(operator, value), tail),
            None => (Token::Plain(token), tail),
        }
    }

    fn condition(self) -> Option<Condition> {
        let (operator, value) = match self {
            Token::Phrase(phrase) => return text(TextField::SubjectOrBody, phrase),
            Token::Plain(plain) => {
                if plain.starts_with(['-', '+', '(', ')', '{', '}'])
                    || hashify::set!(plain.as_bytes(), "OR", "AROUND")
                {
                    return None;
                }
                return text(TextField::SubjectOrBody, plain);
            }
            Token::Operator(operator, value) => (operator, value),
        };
        if operator.starts_with(['-', '+', '(', '{']) || value.contains(['(', ')', '{', '}']) {
            return None;
        }
        match Operator::of(operator)? {
            Operator::From if value.eq_ignore_ascii_case("me") => None,
            Operator::To if value.eq_ignore_ascii_case("me") => {
                Some(Condition::SentToMe(Placement::ToOrCc))
            }
            Operator::Cc if value.eq_ignore_ascii_case("me") => {
                Some(Condition::SentToMe(Placement::Cc))
            }
            Operator::From => address(AddressField::From, value),
            Operator::To => address(AddressField::ToOrCc, value),
            Operator::Cc => address(AddressField::Cc, value),
            Operator::Subject => text(TextField::Subject, value),
            Operator::Filename => text(TextField::AttachmentName, value),
            Operator::Has => value
                .eq_ignore_ascii_case("attachment")
                .then_some(Condition::HasAttachment),
            Operator::Larger => bytes(value).map(|size| Condition::SizeOver(over(size))),
            Operator::Smaller => bytes(value).map(|size| Condition::SizeUnder(under(size))),
        }
    }
}

fn terms(query: &str) -> Result<Vec<Condition>, Box<str>> {
    let mut conditions = Vec::new();
    let mut rest = query.trim_start();
    while !rest.is_empty() {
        let (token, tail) = Token::next(rest);
        rest = tail.trim_start();
        match token {
            Token::Plain("AND") => {}
            token => conditions.push(token.condition().ok_or_else(|| token.raw())?),
        }
    }
    Ok(conditions)
}

fn criterion(field: AddressField, value: &str) -> Result<Option<Condition>, LossReason> {
    if value.contains(['(', ')']) || value.split_whitespace().any(|word| word.starts_with('-')) {
        return Err(LossReason::QueryTerm(value.into()));
    }
    if !value.contains(['{', '}'])
        && value
            .split('|')
            .flat_map(|part| part.split(" OR "))
            .any(|alternative| alternative.trim().contains(char::is_whitespace))
    {
        return Err(LossReason::Condition("a display name in from or to"));
    }
    if !value.contains(['{', '}', '|']) && !value.split_whitespace().any(|word| word == "OR") {
        return Ok(address(field, value));
    }
    let values = values(
        value
            .split(|c: char| c.is_whitespace() || matches!(c, '{' | '}' | '|'))
            .filter(|part| *part != "OR"),
    );
    Ok((!values.is_empty()).then_some(Condition::Address {
        field,
        op: AddressOp::Contains,
        values,
    }))
}

fn address(field: AddressField, value: &str) -> Option<Condition> {
    let values = values([value]);
    (!values.is_empty()).then_some(Condition::Address {
        field,
        op: AddressOp::Contains,
        values,
    })
}

fn text(field: TextField, value: &str) -> Option<Condition> {
    let values = values([value]);
    (!values.is_empty()).then_some(Condition::Text {
        field,
        op: TextOp::Contains,
        values,
    })
}

fn bytes(value: &str) -> Option<u64> {
    let (digits, unit) = if let Some(digits) = value.strip_suffix(['k', 'K']) {
        (digits, KIB)
    } else if let Some(digits) = value.strip_suffix(['m', 'M']) {
        (digits, MIB)
    } else {
        (value, 1)
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

fn over(bytes: u64) -> u64 {
    (bytes / KIB).clamp(1, MAX_KILOBYTES)
}

fn under(bytes: u64) -> u64 {
    bytes.div_ceil(KIB).clamp(1, MAX_KILOBYTES)
}

impl GmailAction {
    fn apply_to(&self, labels: &MailboxIndex, names: LabelNames<'_>, draft: &mut Draft) {
        let mut trash = false;
        let mut copies = Vec::new();
        for id in &self.add_label_ids {
            match SystemLabel::of(id) {
                Some(SystemLabel::Starred) => draft.actions.push(Action::MarkAsFlagged),
                Some(SystemLabel::Important) => {
                    draft
                        .actions
                        .push(Action::AddKeywords(vec![IMPORTANT.into()]));
                }
                Some(SystemLabel::Trash) => trash = true,
                Some(SystemLabel::Spam) => draft.actions.push(Action::MoveToJunk),
                Some(SystemLabel::Inbox) => {}
                Some(SystemLabel::Unread) => draft.drop_part(LossReason::Action("mark as unread")),
                Some(SystemLabel::Category) => {
                    draft.drop_part(LossReason::Action("category label"));
                }
                None => match labels.get(id) {
                    Some(local) => copies.push(local),
                    None => draft.drop_part(LossReason::FolderMissing(names.name(id).into())),
                },
            }
        }
        let mut archive = false;
        for id in &self.remove_label_ids {
            match SystemLabel::of(id) {
                Some(SystemLabel::Inbox) => archive = true,
                Some(SystemLabel::Unread) => draft.actions.push(Action::MarkAsRead),
                Some(SystemLabel::Starred) => draft.actions.push(Action::ClearFlag),
                Some(SystemLabel::Important) => {
                    draft
                        .actions
                        .push(Action::RemoveKeywords(vec![IMPORTANT.into()]));
                }
                Some(SystemLabel::Spam) => {
                    draft.drop_part(LossReason::Action("never send to spam"));
                }
                Some(SystemLabel::Trash | SystemLabel::Category) | None => {
                    draft.drop_part(LossReason::Action("remove a label"));
                }
            }
        }
        if let Some(forward) = &self.forward {
            draft.redirect([forward.as_ref()], true);
        }
        let moved = (archive && !trash).then(|| copies.pop()).flatten();
        draft.actions.extend(copies.into_iter().map(Action::CopyTo));
        if trash {
            draft.actions.push(Action::MoveToTrash);
        } else if let Some(local) = moved {
            draft.actions.push(Action::MoveTo(local));
        } else if archive {
            match labels.archive() {
                Some(local) => draft.actions.push(Action::MoveTo(local)),
                None => draft.drop_part(LossReason::FolderMissing("Archive".into())),
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/rules/gmail/tests.rs"]
mod tests;
