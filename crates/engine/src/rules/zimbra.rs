/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::wire::{Action, AddressField, AddressOp, Condition, Placement, TextField, TextOp};
use super::{
    Converted, Draft, Importance, LossReason, MAX_KILOBYTES, MailboxIndex, RuleCaps, domain,
    header_name, values,
};

const SUBJECT: &str = "subject";
const PRIORITY: Importance = Importance::High;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZimbraFilterRule {
    pub name: Box<str>,
    pub active: bool,
    pub any_of: bool,
    pub tests: Vec<ZimbraTest>,
    pub actions: Vec<ZimbraAction>,
    pub nested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZimbraTest {
    pub negative: bool,
    pub kind: ZimbraTestKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZimbraTestKind {
    Header(StringTest),
    Address {
        test: StringTest,
        part: AddressPart,
    },
    Envelope {
        test: StringTest,
        part: AddressPart,
    },
    Size {
        over: bool,
        bytes: u64,
    },
    Body {
        value: Box<str>,
        case_sensitive: bool,
    },
    Attachment,
    Importance(Importance),
    Flagged(ZimbraFlag),
    HeaderExists(Box<str>),
    Me {
        headers: Vec<Box<str>>,
    },
    List,
    Other(Box<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringTest {
    pub headers: Vec<Box<str>>,
    pub comparison: Option<StringComparison>,
    pub value: Box<str>,
    pub case_sensitive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringComparison {
    Is,
    Contains,
    Matches,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressPart {
    All,
    LocalPart,
    Domain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZimbraFlag {
    Flagged,
    Read,
    Priority,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZimbraAction {
    Keep,
    Discard,
    FileInto { folder: Box<str>, copy: bool },
    Flag(ZimbraFlag),
    Tag(Box<str>),
    Redirect { address: Box<str>, copy: bool },
    Stop,
    Other(Box<str>),
}

impl StringComparison {
    fn text(self) -> TextOp {
        match self {
            StringComparison::Is => TextOp::Is,
            StringComparison::Contains => TextOp::Contains,
            StringComparison::Matches => TextOp::Matches,
        }
    }

    fn address(self) -> AddressOp {
        match self {
            StringComparison::Is => AddressOp::Is,
            StringComparison::Contains => AddressOp::Contains,
            StringComparison::Matches => AddressOp::Matches,
        }
    }
}

pub fn convert(rules: &[ZimbraFilterRule], mailboxes: &MailboxIndex, caps: RuleCaps) -> Converted {
    Converted::from_drafts(
        rules
            .iter()
            .zip(0i64..)
            .map(|(rule, position)| rule.draft(position, mailboxes))
            .collect(),
        caps,
    )
}

impl ZimbraFilterRule {
    fn draft(&self, position: i64, mailboxes: &MailboxIndex) -> Draft {
        let mut draft = Draft::new(&self.name, &self.name, position, self.active);
        if self.nested {
            draft.drop_rule(LossReason::Nested);
        }
        draft.match_all = !self.any_of;
        for test in &self.tests {
            let Some(condition) = test.kind.condition(&mut draft) else {
                continue;
            };
            match (test.negative, self.any_of) {
                (false, _) => draft.conditions.push(condition),
                (true, false) => draft.exceptions.push(condition),
                (true, true) => {
                    draft.drop_rule(LossReason::Condition("a negated test in an any-of rule"))
                }
            }
        }
        let inbox = if self.actions.contains(&ZimbraAction::Keep) {
            Inbox::Kept
        } else {
            Inbox::Left
        };
        for action in &self.actions {
            action.apply_to(inbox, mailboxes, &mut draft);
        }
        draft
    }
}

impl ZimbraTestKind {
    fn condition(&self, draft: &mut Draft) -> Option<Condition> {
        let condition = match self {
            ZimbraTestKind::Header(test) => test.header(),
            ZimbraTestKind::Address { test, part } => test.address(*part).inspect(|condition| {
                if matches!(
                    condition,
                    Condition::Address {
                        op: AddressOp::Domain,
                        ..
                    }
                ) {
                    draft.approximate(LossReason::Subdomains);
                }
            }),
            ZimbraTestKind::Envelope { test, part } => test.envelope(*part),
            ZimbraTestKind::Size { over, bytes } => {
                let kilobytes = if *over {
                    bytes / 1024
                } else {
                    bytes.div_ceil(1024)
                };
                let kilobytes = kilobytes.clamp(1, MAX_KILOBYTES);
                Ok(if *over {
                    Condition::SizeOver(kilobytes)
                } else {
                    Condition::SizeUnder(kilobytes)
                })
            }
            ZimbraTestKind::Body {
                value,
                case_sensitive: false,
            } => single(value).map(|values| Condition::Text {
                field: TextField::Body,
                op: TextOp::Contains,
                values,
            }),
            ZimbraTestKind::Body { .. } => Err(LossReason::Condition("case-sensitive body test")),
            ZimbraTestKind::Attachment => Ok(Condition::HasAttachment),
            ZimbraTestKind::Importance(level) => Ok(Condition::Importance(*level)),
            ZimbraTestKind::Flagged(ZimbraFlag::Flagged) => Ok(Condition::Flagged),
            ZimbraTestKind::Flagged(_) => Err(LossReason::Condition("read or priority flag test")),
            ZimbraTestKind::HeaderExists(header) => header_name(header)
                .map(Condition::HeaderExists)
                .ok_or(LossReason::Condition("header name")),
            ZimbraTestKind::Me { headers } => Headers(headers)
                .placement()
                .map(Condition::SentToMe)
                .ok_or(LossReason::Condition("me test on other headers")),
            ZimbraTestKind::List => Ok(Condition::MailingList),
            ZimbraTestKind::Other(_) => Err(LossReason::Condition("Zimbra-specific test")),
        };
        condition.map_err(|reason| draft.drop_rule(reason)).ok()
    }
}

fn single(value: &str) -> Result<Vec<Box<str>>, LossReason> {
    let values = values([value]);
    if values.is_empty() {
        Err(LossReason::EmptyValue)
    } else {
        Ok(values)
    }
}

impl StringTest {
    fn comparison(&self) -> Result<StringComparison, LossReason> {
        if self.case_sensitive {
            return Err(LossReason::Condition("case-sensitive comparison"));
        }
        self.comparison
            .ok_or(LossReason::Condition("numeric or count comparison"))
    }

    fn header(&self) -> Result<Condition, LossReason> {
        let comparison = self.comparison()?;
        let [name] = self.headers.as_slice() else {
            return Err(LossReason::Condition("a test on several headers"));
        };
        let values = single(&self.value)?;
        let name = header_name(name).ok_or(LossReason::Condition("header name"))?;
        Ok(if *name == *SUBJECT {
            Condition::Text {
                field: TextField::Subject,
                op: comparison.text(),
                values,
            }
        } else {
            Condition::Header {
                header: name,
                op: comparison.text(),
                values,
            }
        })
    }

    fn address(&self, part: AddressPart) -> Result<Condition, LossReason> {
        let comparison = self.comparison()?;
        let op = match (part, comparison) {
            (AddressPart::All, comparison) => comparison.address(),
            (AddressPart::Domain, StringComparison::Is) => AddressOp::Domain,
            _ => return Err(LossReason::Condition("address part test")),
        };
        let field = Headers(&self.headers)
            .address_field()
            .ok_or(LossReason::Condition("address test on other headers"))?;
        let values = match op {
            AddressOp::Domain => vec![domain(&self.value).ok_or(LossReason::Condition("domain"))?],
            _ => single(&self.value)?,
        };
        Ok(Condition::Address { field, op, values })
    }

    fn envelope(&self, part: AddressPart) -> Result<Condition, LossReason> {
        let comparison = self.comparison()?;
        match (part, self.headers.as_slice()) {
            (AddressPart::All, [to]) if to.trim().eq_ignore_ascii_case("to") => {
                Ok(Condition::Address {
                    field: AddressField::RecipientAddress,
                    op: comparison.address(),
                    values: single(&self.value)?,
                })
            }
            _ => Err(LossReason::Condition("envelope test")),
        }
    }
}

#[derive(Clone, Copy)]
struct Headers<'a>(&'a [Box<str>]);

impl Headers<'_> {
    fn kinds(self) -> (bool, bool, bool) {
        self.0
            .iter()
            .fold((false, false, false), |(from, to, cc), header| {
                let header = header.trim();
                (
                    from || header.eq_ignore_ascii_case("from"),
                    to || header.eq_ignore_ascii_case("to"),
                    cc || header.eq_ignore_ascii_case("cc"),
                )
            })
    }

    fn address_field(self) -> Option<AddressField> {
        let known = self.kinds();
        if self.0.len() != usize::from(known.0) + usize::from(known.1) + usize::from(known.2) {
            return None;
        }
        match known {
            (true, false, false) => Some(AddressField::From),
            (false, true, false) => Some(AddressField::To),
            (false, false, true) => Some(AddressField::Cc),
            (false, true, true) => Some(AddressField::ToOrCc),
            _ => None,
        }
    }

    fn placement(self) -> Option<Placement> {
        match self.address_field()? {
            AddressField::To => Some(Placement::To),
            AddressField::Cc => Some(Placement::Cc),
            AddressField::ToOrCc => Some(Placement::ToOrCc),
            AddressField::From | AddressField::RecipientAddress => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inbox {
    Kept,
    Left,
}

impl ZimbraAction {
    fn apply_to(&self, inbox: Inbox, mailboxes: &MailboxIndex, draft: &mut Draft) {
        let kept = inbox == Inbox::Kept;
        match self {
            ZimbraAction::Keep => {}
            ZimbraAction::Discard if kept => {}
            ZimbraAction::Discard => draft.actions.push(Action::Discard),
            ZimbraAction::FileInto { folder, copy } => match mailboxes.get(folder) {
                Some(local) if *copy || kept => draft.actions.push(Action::CopyTo(local)),
                Some(local) => draft.actions.push(Action::MoveTo(local)),
                None => draft.drop_part(LossReason::FolderMissing(folder.clone())),
            },
            ZimbraAction::Flag(ZimbraFlag::Read) => draft.actions.push(Action::MarkAsRead),
            ZimbraAction::Flag(ZimbraFlag::Flagged) => draft.actions.push(Action::MarkAsFlagged),
            ZimbraAction::Flag(ZimbraFlag::Priority) => {
                draft.actions.push(Action::SetImportance(PRIORITY));
            }
            ZimbraAction::Tag(tag) => {
                if let Some(keyword) = draft.keyword(tag) {
                    draft.actions.push(Action::AddKeywords(vec![keyword]));
                }
            }
            ZimbraAction::Redirect { address, copy } => {
                draft.redirect([address.as_ref()], *copy || kept);
            }
            ZimbraAction::Stop => draft.stop = true,
            ZimbraAction::Other(_) => draft.drop_part(LossReason::Action("Zimbra-specific action")),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/rules/zimbra/tests.rs"]
mod tests;
