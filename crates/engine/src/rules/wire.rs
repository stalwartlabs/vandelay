/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde_json::{Map, Value, json};

use crate::archive::LocalId;

use super::MailRuleRow;

const TYPE: &str = "@type";
pub(super) const LOCAL_MAILBOX_ID: &str = "localMailboxId";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressField {
    From,
    To,
    Cc,
    ToOrCc,
    RecipientAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressOp {
    Is,
    Contains,
    Domain,
    Matches,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextField {
    Subject,
    Body,
    SubjectOrBody,
    AttachmentName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextOp {
    Contains,
    Is,
    Matches,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    To,
    Cc,
    ToOrCc,
    NotTo,
    OnlyTo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Importance {
    Low,
    Normal,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensitivity {
    Normal,
    Personal,
    Private,
    Confidential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    MeetingRequest,
    MeetingResponse,
    NonDeliveryReport,
    ReadReceipt,
    AutomaticReply,
    Signed,
    Encrypted,
    AutomaticForward,
    Voicemail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Condition {
    Address {
        field: AddressField,
        op: AddressOp,
        values: Vec<Box<str>>,
    },
    Text {
        field: TextField,
        op: TextOp,
        values: Vec<Box<str>>,
    },
    Header {
        header: Box<str>,
        op: TextOp,
        values: Vec<Box<str>>,
    },
    HeaderExists(Box<str>),
    SentToMe(Placement),
    SizeOver(u64),
    SizeUnder(u64),
    SizeBetween {
        min: Option<u64>,
        max: Option<u64>,
    },
    Importance(Importance),
    Sensitivity(Sensitivity),
    MessageType(MessageKind),
    HasAttachment,
    MailingList,
    Flagged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Action {
    MoveTo(LocalId),
    CopyTo(LocalId),
    MoveToTrash,
    MoveToJunk,
    Discard,
    MarkAsRead,
    MarkAsFlagged,
    ClearFlag,
    AddKeywords(Vec<Box<str>>),
    RemoveKeywords(Vec<Box<str>>),
    Redirect {
        addresses: Vec<Box<str>>,
        keep_copy: bool,
    },
    SetImportance(Importance),
}

impl AddressField {
    const fn as_str(self) -> &'static str {
        match self {
            AddressField::From => "From",
            AddressField::To => "To",
            AddressField::Cc => "Cc",
            AddressField::ToOrCc => "ToOrCc",
            AddressField::RecipientAddress => "RecipientAddress",
        }
    }
}

impl AddressOp {
    const fn as_str(self) -> &'static str {
        match self {
            AddressOp::Is => "is",
            AddressOp::Contains => "contains",
            AddressOp::Domain => "domain",
            AddressOp::Matches => "matches",
        }
    }
}

impl TextField {
    const fn as_str(self) -> &'static str {
        match self {
            TextField::Subject => "Subject",
            TextField::Body => "Body",
            TextField::SubjectOrBody => "SubjectOrBody",
            TextField::AttachmentName => "AttachmentName",
        }
    }
}

impl TextOp {
    const fn as_str(self) -> &'static str {
        match self {
            TextOp::Contains => "contains",
            TextOp::Is => "is",
            TextOp::Matches => "matches",
        }
    }
}

impl Placement {
    const fn as_str(self) -> &'static str {
        match self {
            Placement::To => "to",
            Placement::Cc => "cc",
            Placement::ToOrCc => "toOrCc",
            Placement::NotTo => "notTo",
            Placement::OnlyTo => "onlyTo",
        }
    }
}

impl Importance {
    const fn as_str(self) -> &'static str {
        match self {
            Importance::Low => "low",
            Importance::Normal => "normal",
            Importance::High => "high",
        }
    }
}

impl Sensitivity {
    const fn as_str(self) -> &'static str {
        match self {
            Sensitivity::Normal => "normal",
            Sensitivity::Personal => "personal",
            Sensitivity::Private => "private",
            Sensitivity::Confidential => "confidential",
        }
    }
}

impl MessageKind {
    const fn as_str(self) -> &'static str {
        match self {
            MessageKind::MeetingRequest => "meetingRequest",
            MessageKind::MeetingResponse => "meetingResponse",
            MessageKind::NonDeliveryReport => "nonDeliveryReport",
            MessageKind::ReadReceipt => "readReceipt",
            MessageKind::AutomaticReply => "automaticReply",
            MessageKind::Signed => "signed",
            MessageKind::Encrypted => "encrypted",
            MessageKind::AutomaticForward => "automaticForward",
            MessageKind::Voicemail => "voicemail",
        }
    }
}

fn set(values: &[Box<str>]) -> Value {
    Value::Object(
        values
            .iter()
            .map(|value| (value.to_string(), Value::Bool(true)))
            .collect(),
    )
}

fn unit(name: &str) -> Value {
    json!({ TYPE: name })
}

impl Condition {
    pub(super) fn values(&self) -> &[Box<str>] {
        match self {
            Condition::Address { values, .. }
            | Condition::Text { values, .. }
            | Condition::Header { values, .. } => values,
            _ => &[],
        }
    }

    pub(super) fn wire(&self) -> Value {
        match self {
            Condition::Address { field, op, values } => {
                json!({ TYPE: field.as_str(), "operator": op.as_str(), "values": set(values) })
            }
            Condition::Text { field, op, values } => {
                json!({ TYPE: field.as_str(), "operator": op.as_str(), "values": set(values) })
            }
            Condition::Header { header, op, values } => json!({
                TYPE: "Header",
                "header": header,
                "operator": op.as_str(),
                "values": set(values),
            }),
            Condition::HeaderExists(header) => json!({ TYPE: "HeaderExists", "header": header }),
            Condition::SentToMe(placement) => {
                json!({ TYPE: "SentToMe", "placement": placement.as_str() })
            }
            Condition::SizeOver(kilobytes) => json!({ TYPE: "SizeOver", "kilobytes": kilobytes }),
            Condition::SizeUnder(kilobytes) => {
                json!({ TYPE: "SizeUnder", "kilobytes": kilobytes })
            }
            Condition::SizeBetween { min, max } => json!({
                TYPE: "SizeBetween",
                "minKilobytes": min,
                "maxKilobytes": max,
            }),
            Condition::Importance(level) => json!({ TYPE: "Importance", "level": level.as_str() }),
            Condition::Sensitivity(level) => {
                json!({ TYPE: "Sensitivity", "level": level.as_str() })
            }
            Condition::MessageType(kind) => json!({ TYPE: "MessageType", "kind": kind.as_str() }),
            Condition::HasAttachment => unit("HasAttachment"),
            Condition::MailingList => unit("MailingList"),
            Condition::Flagged => unit("Flagged"),
        }
    }
}

impl MailRuleRow {
    pub fn redirects(&self) -> usize {
        self.redirect_addresses().count()
    }

    pub fn redirect_addresses(&self) -> impl Iterator<Item = &str> {
        (self.rule.get("isEnabled") == Some(&Value::Bool(true)))
            .then(|| self.rule.get("actions").and_then(Value::as_object))
            .flatten()
            .into_iter()
            .flat_map(Map::values)
            .filter(|action| action.get(TYPE).and_then(Value::as_str) == Some("Redirect"))
            .filter_map(|action| action.get("addresses").and_then(Value::as_object))
            .flat_map(Map::keys)
            .map(String::as_str)
    }
}

impl Action {
    pub(super) fn redirects(&self) -> usize {
        match self {
            Action::Redirect { addresses, .. } => addresses.len(),
            _ => 0,
        }
    }

    pub(super) fn values(&self) -> &[Box<str>] {
        match self {
            Action::AddKeywords(keywords) | Action::RemoveKeywords(keywords) => keywords,
            Action::Redirect { addresses, .. } => addresses,
            _ => &[],
        }
    }

    pub(super) fn wire(&self) -> Value {
        match self {
            Action::MoveTo(local) => {
                json!({ TYPE: "MoveTo", LOCAL_MAILBOX_ID: local.get() })
            }
            Action::CopyTo(local) => {
                json!({ TYPE: "CopyTo", LOCAL_MAILBOX_ID: local.get() })
            }
            Action::MoveToTrash => unit("MoveToTrash"),
            Action::MoveToJunk => unit("MoveToJunk"),
            Action::Discard => unit("Discard"),
            Action::MarkAsRead => unit("MarkAsRead"),
            Action::MarkAsFlagged => unit("MarkAsFlagged"),
            Action::ClearFlag => unit("ClearFlag"),
            Action::AddKeywords(keywords) => {
                json!({ TYPE: "AddKeywords", "keywords": set(keywords) })
            }
            Action::RemoveKeywords(keywords) => {
                json!({ TYPE: "RemoveKeywords", "keywords": set(keywords) })
            }
            Action::Redirect {
                addresses,
                keep_copy,
            } => json!({
                TYPE: "Redirect",
                "addresses": set(addresses),
                "keepCopy": keep_copy,
            }),
            Action::SetImportance(level) => {
                json!({ TYPE: "SetImportance", "level": level.as_str() })
            }
        }
    }
}

pub(crate) fn indexed(items: impl Iterator<Item = Value>) -> Value {
    Value::Object(
        items
            .enumerate()
            .map(|(index, item)| (index.to_string(), item))
            .collect::<Map<String, Value>>(),
    )
}
