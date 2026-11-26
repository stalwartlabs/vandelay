/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::archive::Store;
use crate::archive::sources::SourceKind;
use crate::error::Error;
use crate::types::ObjectType;

use super::wire::{
    Action, AddressField, AddressOp, Condition, Importance, MessageKind, Placement, Sensitivity,
    TextField, TextOp,
};
use super::{Converted, Draft, LossReason, MAX_KILOBYTES, MailboxIndex, RuleCaps, keyword, values};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GraphRule {
    pub id: Box<str>,
    pub display_name: Box<str>,
    pub sequence: i64,
    #[serde(default = "enabled")]
    pub is_enabled: bool,
    pub conditions: Option<GraphPredicates>,
    pub exceptions: Option<GraphPredicates>,
    pub actions: Option<GraphActions>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GraphPredicates {
    pub body_contains: Vec<Box<str>>,
    pub body_or_subject_contains: Vec<Box<str>>,
    pub subject_contains: Vec<Box<str>>,
    pub sender_contains: Vec<Box<str>>,
    pub recipient_contains: Vec<Box<str>>,
    pub header_contains: Vec<Box<str>>,
    pub categories: Vec<Box<str>>,
    pub from_addresses: Vec<GraphRecipient>,
    pub sent_to_addresses: Vec<GraphRecipient>,
    pub has_attachments: bool,
    pub is_approval_request: bool,
    pub is_automatic_forward: bool,
    pub is_automatic_reply: bool,
    pub is_encrypted: bool,
    pub is_meeting_request: bool,
    pub is_meeting_response: bool,
    pub is_non_delivery_report: bool,
    pub is_permission_controlled: bool,
    pub is_read_receipt: bool,
    pub is_signed: bool,
    pub is_voicemail: bool,
    pub not_sent_to_me: bool,
    pub sent_cc_me: bool,
    pub sent_only_to_me: bool,
    pub sent_to_me: bool,
    pub sent_to_or_cc_me: bool,
    pub importance: Option<GraphImportance>,
    pub sensitivity: Option<GraphSensitivity>,
    pub message_action_flag: Option<Box<str>>,
    pub within_size_range: Option<GraphSizeRange>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GraphActions {
    pub move_to_folder: Option<Box<str>>,
    pub copy_to_folder: Option<Box<str>>,
    pub delete: bool,
    pub permanent_delete: bool,
    pub mark_as_read: bool,
    pub mark_importance: Option<GraphImportance>,
    pub assign_categories: Vec<Box<str>>,
    pub forward_to: Vec<GraphRecipient>,
    pub forward_as_attachment_to: Vec<GraphRecipient>,
    pub redirect_to: Vec<GraphRecipient>,
    pub stop_processing_rules: bool,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GraphRecipient {
    pub email_address: GraphEmailAddress,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GraphEmailAddress {
    pub address: Option<Box<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GraphImportance {
    Low,
    Normal,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GraphSensitivity {
    Normal,
    Personal,
    Private,
    Confidential,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GraphSizeRange {
    pub minimum_size: u64,
    pub maximum_size: u64,
}

#[derive(Clone, Copy)]
enum Side {
    Condition,
    Exception,
}

fn enabled() -> bool {
    true
}

impl GraphImportance {
    pub(crate) fn parse(text: &str) -> Option<GraphImportance> {
        hashify::map_ignore_case!(
            text.as_bytes(),
            GraphImportance,
            "Low" => GraphImportance::Low,
            "Normal" => GraphImportance::Normal,
            "High" => GraphImportance::High,
        )
        .copied()
    }

    fn level(self) -> Importance {
        match self {
            GraphImportance::Low => Importance::Low,
            GraphImportance::Normal => Importance::Normal,
            GraphImportance::High => Importance::High,
        }
    }
}

impl GraphSensitivity {
    pub(crate) fn parse(text: &str) -> Option<GraphSensitivity> {
        hashify::map_ignore_case!(
            text.as_bytes(),
            GraphSensitivity,
            "Normal" => GraphSensitivity::Normal,
            "Personal" => GraphSensitivity::Personal,
            "Private" => GraphSensitivity::Private,
            "Confidential" => GraphSensitivity::Confidential,
        )
        .copied()
    }

    fn level(self) -> Sensitivity {
        match self {
            GraphSensitivity::Normal => Sensitivity::Normal,
            GraphSensitivity::Personal => Sensitivity::Personal,
            GraphSensitivity::Private => Sensitivity::Private,
            GraphSensitivity::Confidential => Sensitivity::Confidential,
        }
    }
}

impl Side {
    fn reason(self, what: &'static str) -> LossReason {
        match self {
            Side::Condition => LossReason::Condition(what),
            Side::Exception => LossReason::Exception(what),
        }
    }

    fn unknown(self, what: &str) -> LossReason {
        match self {
            Side::Condition => LossReason::UnknownCondition(what.into()),
            Side::Exception => LossReason::UnknownException(what.into()),
        }
    }
}

fn unknown(other: &Map<String, Value>) -> Option<&str> {
    other
        .iter()
        .find(|(key, value)| !key.starts_with('@') && is_set(value))
        .map(|(key, _)| key.as_str())
}

fn is_set(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        Value::String(text) => !text.is_empty(),
        Value::Bool(true) | Value::Number(_) => true,
    }
}

impl MailboxIndex {
    pub(super) fn from_graph(store: Store<'_>) -> Result<MailboxIndex, Error> {
        let Some(source) = store.sources().single(SourceKind::ExchangeGraph)? else {
            return Ok(MailboxIndex::default());
        };
        Ok(store
            .graph_ids(source)
            .all(ObjectType::Mailbox)?
            .into_iter()
            .collect())
    }
}

pub fn convert(rules: &[GraphRule], mailboxes: &MailboxIndex, caps: RuleCaps) -> Converted {
    Converted::from_drafts(
        rules.iter().map(|rule| rule.draft(mailboxes)).collect(),
        caps,
    )
}

impl GraphRule {
    fn draft(&self, mailboxes: &MailboxIndex) -> Draft {
        let mut draft = Draft::new(
            &self.id,
            &self.display_name,
            self.sequence.max(0),
            self.is_enabled,
        );
        if let Some(conditions) = &self.conditions {
            let mut list = Vec::new();
            conditions.collect_into(Side::Condition, &mut list, &mut draft);
            draft.conditions = list;
        }
        if let Some(exceptions) = &self.exceptions {
            let mut list = Vec::new();
            exceptions.collect_into(Side::Exception, &mut list, &mut draft);
            draft.exceptions = list;
        }
        if let Some(actions) = &self.actions {
            actions.apply_to(mailboxes, &mut draft);
        }
        draft
    }
}

impl GraphPredicates {
    fn collect_into(&self, side: Side, list: &mut Vec<Condition>, draft: &mut Draft) {
        let texts = [
            (TextField::Subject, &self.subject_contains),
            (TextField::Body, &self.body_contains),
            (TextField::SubjectOrBody, &self.body_or_subject_contains),
        ];
        for (field, source) in texts {
            add(list, draft, source.len(), strings(source), |values| {
                Condition::Text {
                    field,
                    op: TextOp::Contains,
                    values,
                }
            });
        }
        let addresses = [
            (
                AddressField::From,
                AddressOp::Contains,
                strings(&self.sender_contains),
                self.sender_contains.len(),
            ),
            (
                AddressField::From,
                AddressOp::Is,
                recipients(&self.from_addresses),
                self.from_addresses.len(),
            ),
            (
                AddressField::ToOrCc,
                AddressOp::Contains,
                strings(&self.recipient_contains),
                self.recipient_contains.len(),
            ),
            (
                AddressField::To,
                AddressOp::Is,
                recipients(&self.sent_to_addresses),
                self.sent_to_addresses.len(),
            ),
        ];
        for (field, op, values, given) in addresses {
            add(list, draft, given, values, |values| Condition::Address {
                field,
                op,
                values,
            });
        }
        for (set, placement) in [
            (self.sent_to_me, Placement::To),
            (self.sent_cc_me, Placement::Cc),
            (self.sent_to_or_cc_me, Placement::ToOrCc),
            (self.sent_only_to_me, Placement::OnlyTo),
            (self.not_sent_to_me, Placement::NotTo),
        ] {
            if set {
                list.push(Condition::SentToMe(placement));
            }
        }
        if let Some(range) = self.within_size_range {
            let bound = |size: u64| (size > 0).then_some(size.min(MAX_KILOBYTES));
            match (bound(range.minimum_size), bound(range.maximum_size)) {
                (None, None) => {}
                (Some(min), Some(max)) if min > max => {
                    draft.drop_rule(side.reason("withinSizeRange"));
                }
                (min, max) => list.push(Condition::SizeBetween { min, max }),
            }
        }
        if self.has_attachments {
            list.push(Condition::HasAttachment);
        }
        if let Some(importance) = self.importance {
            list.push(Condition::Importance(importance.level()));
        }
        if let Some(sensitivity) = self.sensitivity {
            list.push(Condition::Sensitivity(sensitivity.level()));
        }
        for (set, kind) in [
            (self.is_automatic_reply, MessageKind::AutomaticReply),
            (self.is_automatic_forward, MessageKind::AutomaticForward),
            (self.is_meeting_request, MessageKind::MeetingRequest),
            (self.is_meeting_response, MessageKind::MeetingResponse),
            (self.is_non_delivery_report, MessageKind::NonDeliveryReport),
            (self.is_read_receipt, MessageKind::ReadReceipt),
            (self.is_signed, MessageKind::Signed),
            (self.is_encrypted, MessageKind::Encrypted),
            (self.is_voicemail, MessageKind::Voicemail),
        ] {
            if set {
                list.push(Condition::MessageType(kind));
            }
        }
        if let Some(name) = unknown(&self.other) {
            draft.drop_rule(side.unknown(name));
        }
        for (present, what) in [
            (!self.header_contains.is_empty(), "headerContains"),
            (!self.categories.is_empty(), "categories"),
            (self.is_approval_request, "isApprovalRequest"),
            (self.is_permission_controlled, "isPermissionControlled"),
            (self.message_action_flag.is_some(), "messageActionFlag"),
        ] {
            if present {
                draft.drop_rule(side.reason(what));
            }
        }
    }
}

fn add(
    list: &mut Vec<Condition>,
    draft: &mut Draft,
    given: usize,
    values: Vec<Box<str>>,
    make: impl FnOnce(Vec<Box<str>>) -> Condition,
) {
    if given == 0 {
        return;
    }
    if values.is_empty() {
        draft.drop_rule(LossReason::EmptyValue);
    } else {
        list.push(make(values));
    }
}

fn strings(source: &[Box<str>]) -> Vec<Box<str>> {
    values(source.iter().map(AsRef::as_ref))
}

fn recipients(source: &[GraphRecipient]) -> Vec<Box<str>> {
    values(
        source
            .iter()
            .filter_map(|recipient| recipient.email_address.address.as_deref()),
    )
}

impl GraphActions {
    fn apply_to(&self, mailboxes: &MailboxIndex, draft: &mut Draft) {
        if self.mark_as_read {
            draft.actions.push(Action::MarkAsRead);
        }
        if let Some(importance) = self.mark_importance {
            draft
                .actions
                .push(Action::SetImportance(importance.level()));
        }
        if !self.assign_categories.is_empty() {
            let keywords: Vec<Box<str>> = self
                .assign_categories
                .iter()
                .filter_map(|category| {
                    draft.approximate(LossReason::Keyword(category.clone()));
                    keyword(category)
                })
                .collect();
            if !keywords.is_empty() {
                draft.actions.push(Action::AddKeywords(keywords));
            }
        }
        let delivered = draft.notes.len();
        draft.redirect(
            self.forward_to
                .iter()
                .chain(&self.redirect_to)
                .filter_map(|recipient| recipient.email_address.address.as_deref()),
            true,
        );
        if !self.forward_as_attachment_to.is_empty() {
            draft.drop_part(LossReason::Action("forwardAsAttachmentTo"));
        }
        if let Some(folder) = &self.copy_to_folder {
            match mailboxes.get(folder) {
                Some(local) => draft.actions.push(Action::CopyTo(local)),
                None => draft.drop_part(LossReason::FolderMissing(folder.clone())),
            }
        }
        if self.permanent_delete || self.delete {
            if let Some(part) = draft.dropped_since(delivered) {
                draft.drop_rule(LossReason::DeletesAfterLoss(Box::new(part.clone())));
                return;
            }
            draft.actions.push(if self.permanent_delete {
                Action::Discard
            } else {
                Action::MoveToTrash
            });
            if self.move_to_folder.is_some() {
                draft.drop_part(LossReason::Action("moveToFolder"));
            }
        } else if let Some(folder) = &self.move_to_folder {
            match mailboxes.get(folder) {
                Some(local) => draft.actions.push(Action::MoveTo(local)),
                None => draft.drop_part(LossReason::FolderMissing(folder.clone())),
            }
        }
        if let Some(name) = unknown(&self.other) {
            draft.drop_part(LossReason::UnknownAction(name.into()));
        }
        draft.stop = self.stop_processing_rules;
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/rules/graph/tests.rs"]
mod tests;
