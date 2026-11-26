/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io::BufRead;

use quick_xml::NsReader;
use quick_xml::events::{BytesStart, Event};
use serde_json::{Map, Value};

use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::parse::{Attrs, ResponseMessage, TextBuf, Trim, XmlBool};
use crate::rules::LossReason;
use crate::rules::graph::{
    GraphActions, GraphEmailAddress, GraphImportance, GraphPredicates, GraphRecipient, GraphRule,
    GraphSensitivity, GraphSizeRange,
};

const MAX_NODES: usize = 65_536;
const LEGACY_ROUTING: &str = "EX";

#[derive(Debug, Clone, Default)]
pub struct InboxRule {
    pub rule: GraphRule,
    pub state: RuleState,
    pub negated: Option<LossReason>,
    pub legacy: Vec<Box<str>>,
}

#[derive(Clone, Copy)]
enum Side {
    Condition,
    Exception,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RuleState {
    #[default]
    Readable,
    NotSupported,
    InError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OofState {
    Disabled,
    Enabled,
    Scheduled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OofAudience {
    None,
    Known,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OofWindow {
    pub start: Box<str>,
    pub end: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OofSettings {
    pub state: OofState,
    pub audience: OofAudience,
    pub window: Option<OofWindow>,
    pub internal: Box<str>,
    pub external: Box<str>,
}

struct Node {
    name: Box<str>,
    text: TextBuf,
    id: Option<String>,
    children: Vec<usize>,
}

struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    fn read<R: BufRead>(
        xml: &mut NsReader<R>,
        root: &BytesStart<'_>,
        empty: bool,
    ) -> Result<Tree, EwsError> {
        let mut tree = Tree { nodes: Vec::new() };
        tree.open(root, None)?;
        if empty {
            return Ok(tree);
        }
        let mut open = vec![0usize];
        let mut buf = Vec::new();
        while let Some(&parent) = open.last() {
            buf.clear();
            match xml.read_event_into(&mut buf)? {
                Event::Start(ref e) => open.push(tree.open(e, Some(parent))?),
                Event::Empty(ref e) => {
                    tree.open(e, Some(parent))?;
                }
                Event::End(_) => {
                    open.pop();
                }
                Event::Text(t) => tree.nodes[parent].text.0.push_str(&t),
                Event::CData(c) => tree.nodes[parent].text.0.push_str(&c),
                Event::GeneralRef(ref g) => tree.nodes[parent].text.push_ref(g),
                Event::Eof => {
                    return Err(EwsError::Malformed(
                        "an inbox rule or out-of-office answer ends early".to_owned(),
                    ));
                }
                _ => {}
            }
        }
        Ok(tree)
    }

    fn open(&mut self, e: &BytesStart<'_>, parent: Option<usize>) -> Result<usize, EwsError> {
        if self.nodes.len() >= MAX_NODES {
            return Err(EwsError::Malformed(format!(
                "an inbox rule or out-of-office answer has more than {MAX_NODES} elements"
            )));
        }
        let at = self.nodes.len();
        self.nodes.push(Node {
            name: e.local_name().into_inner().into(),
            text: TextBuf::default(),
            id: Attrs(e).value("Id"),
            children: Vec::new(),
        });
        if let Some(parent) = parent {
            self.nodes[parent].children.push(at);
        }
        Ok(at)
    }

    fn children(&self, at: usize) -> impl Iterator<Item = (usize, &Node)> {
        self.nodes[at]
            .children
            .iter()
            .map(|&child| (child, &self.nodes[child]))
    }

    fn folder(&self, at: usize) -> Option<Box<str>> {
        self.children(at)
            .find_map(|(_, node)| node.id.as_deref())
            .map(Box::from)
    }

    fn child(&self, at: usize, name: &str) -> Option<(usize, &Node)> {
        self.children(at)
            .find(|(_, node)| node.name.eq_ignore_ascii_case(name))
    }

    fn text(&self, at: usize, name: &str) -> Option<&str> {
        self.child(at, name).map(|(_, node)| node.text.0.trim())
    }

    fn strings(&self, at: usize) -> Vec<Box<str>> {
        self.children(at)
            .map(|(_, node)| Box::from(node.text.0.as_str()))
            .collect()
    }
}

impl InboxRule {
    pub fn parse(body: &[u8]) -> Result<Vec<InboxRule>, EwsError> {
        let messages = ResponseMessage::parse_all(body, "GetInboxRulesResponse")?;
        if let Some(error) = messages.iter().find_map(ResponseMessage::failure) {
            return Err(error);
        }
        if messages.is_empty() {
            return Err(EwsError::Malformed(
                "GetInboxRules answered without a GetInboxRulesResponse".to_owned(),
            ));
        }
        let mut xml = Trim::Keep.reader(body);
        let mut buf = Vec::new();
        let mut rules = Vec::new();
        loop {
            buf.clear();
            match xml.read_event_into(&mut buf)? {
                Event::Start(ref e) if e.local_name().into_inner().eq_ignore_ascii_case("Rule") => {
                    let tree = Tree::read(&mut xml, e, false)?;
                    rules.push(InboxRule::from_tree(&tree));
                }
                Event::Eof => break,
                _ => {}
            }
        }
        Ok(rules)
    }

    fn from_tree(tree: &Tree) -> InboxRule {
        let mut out = InboxRule::default();
        out.rule.is_enabled = true;
        for (at, node) in tree.children(0) {
            let text = node.text.0.trim();
            hashify::fnc_map_ignore_case!(node.name.as_bytes(),
                "RuleId" => {
                    out.rule.id = text.into();
                },
                "DisplayName" => {
                    out.rule.display_name = text.into();
                },
                "Priority" => {
                    out.rule.sequence = text.parse().unwrap_or_default();
                },
                "IsEnabled" => {
                    out.rule.is_enabled = XmlBool::parse(text);
                },
                "IsNotSupported" => {
                    if XmlBool::parse(text) {
                        out.state = RuleState::NotSupported;
                    }
                },
                "IsInError" => {
                    if XmlBool::parse(text) && out.state == RuleState::Readable {
                        out.state = RuleState::InError;
                    }
                },
                "Conditions" => {
                    out.rule.conditions = Some(out.predicates(tree, at, Side::Condition));
                },
                "Exceptions" => {
                    out.rule.exceptions = Some(out.predicates(tree, at, Side::Exception));
                },
                "Actions" => {
                    out.rule.actions = Some(out.actions(tree, at));
                },
                _ => {}
            );
        }
        out
    }

    fn predicates(&mut self, tree: &Tree, at: usize, side: Side) -> GraphPredicates {
        let mut p = GraphPredicates::default();
        for (at, node) in tree.children(at) {
            let text = node.text.0.trim();
            hashify::fnc_map_ignore_case!(node.name.as_bytes(),
                "ContainsBodyStrings" => {
                    p.body_contains = tree.strings(at);
                },
                "ContainsSubjectOrBodyStrings" => {
                    p.body_or_subject_contains = tree.strings(at);
                },
                "ContainsSubjectStrings" => {
                    p.subject_contains = tree.strings(at);
                },
                "ContainsSenderStrings" => {
                    p.sender_contains = tree.strings(at);
                },
                "ContainsRecipientStrings" => {
                    p.recipient_contains = tree.strings(at);
                },
                "ContainsHeaderStrings" => {
                    p.header_contains = tree.strings(at);
                },
                "Categories" => {
                    p.categories = tree.strings(at);
                },
                "FromAddresses" => {
                    p.from_addresses = self.recipients(tree, at);
                },
                "SentToAddresses" => {
                    p.sent_to_addresses = self.recipients(tree, at);
                },
                "HasAttachments" => {
                    p.has_attachments = XmlBool::parse(text);
                },
                "IsApprovalRequest" => {
                    p.is_approval_request = XmlBool::parse(text);
                },
                "IsAutomaticForward" => {
                    p.is_automatic_forward = XmlBool::parse(text);
                },
                "IsAutomaticReply" => {
                    p.is_automatic_reply = XmlBool::parse(text);
                },
                "IsEncrypted" => {
                    p.is_encrypted = XmlBool::parse(text);
                },
                "IsMeetingRequest" => {
                    p.is_meeting_request = XmlBool::parse(text);
                },
                "IsMeetingResponse" => {
                    p.is_meeting_response = XmlBool::parse(text);
                },
                "IsNDR" => {
                    p.is_non_delivery_report = XmlBool::parse(text);
                },
                "IsPermissionControlled" => {
                    p.is_permission_controlled = XmlBool::parse(text);
                },
                "IsReadReceipt" => {
                    p.is_read_receipt = XmlBool::parse(text);
                },
                "IsSigned" => {
                    p.is_signed = XmlBool::parse(text);
                },
                "IsVoicemail" => {
                    p.is_voicemail = XmlBool::parse(text);
                },
                "NotSentToMe" => {
                    p.not_sent_to_me = self.sent(text, side, "NotSentToMe false");
                },
                "SentCcMe" => {
                    p.sent_cc_me = self.sent(text, side, "SentCcMe false");
                },
                "SentOnlyToMe" => {
                    p.sent_only_to_me = self.sent(text, side, "SentOnlyToMe false");
                },
                "SentToMe" => {
                    p.sent_to_me = self.sent(text, side, "SentToMe false");
                },
                "SentToOrCcMe" => {
                    p.sent_to_or_cc_me = self.sent(text, side, "SentToOrCcMe false");
                },
                "Importance" => {
                    match GraphImportance::parse(text) {
                        Some(level) => p.importance = Some(level),
                        None => unknown(&mut p.other, &node.name),
                    }
                },
                "Sensitivity" => {
                    match GraphSensitivity::parse(text) {
                        Some(level) => p.sensitivity = Some(level),
                        None => unknown(&mut p.other, &node.name),
                    }
                },
                "FlaggedForAction" => {
                    p.message_action_flag = Some(text.into());
                },
                "WithinSizeRange" => {
                    let bound = |name| {
                        tree.text(at, name)
                            .and_then(|size| size.parse().ok())
                            .unwrap_or_default()
                    };
                    p.within_size_range = Some(GraphSizeRange {
                        minimum_size: bound("MinimumSize"),
                        maximum_size: bound("MaximumSize"),
                    });
                },
                _ => {
                    unknown(&mut p.other, &node.name);
                }
            );
        }
        p
    }

    fn actions(&mut self, tree: &Tree, at: usize) -> GraphActions {
        let mut a = GraphActions::default();
        for (at, node) in tree.children(at) {
            let text = node.text.0.trim();
            hashify::fnc_map_ignore_case!(node.name.as_bytes(),
                "MoveToFolder" => {
                    a.move_to_folder = tree.folder(at);
                },
                "CopyToFolder" => {
                    a.copy_to_folder = tree.folder(at);
                },
                "Delete" => {
                    a.delete = XmlBool::parse(text);
                },
                "PermanentDelete" => {
                    a.permanent_delete = XmlBool::parse(text);
                },
                "MarkAsRead" => {
                    a.mark_as_read = XmlBool::parse(text);
                },
                "StopProcessingRules" => {
                    a.stop_processing_rules = XmlBool::parse(text);
                },
                "MarkImportance" => {
                    match GraphImportance::parse(text) {
                        Some(level) => a.mark_importance = Some(level),
                        None => unknown(&mut a.other, &node.name),
                    }
                },
                "AssignCategories" => {
                    a.assign_categories = tree.strings(at);
                },
                "ForwardToRecipients" => {
                    a.forward_to = self.recipients(tree, at);
                },
                "ForwardAsAttachmentToRecipients" => {
                    a.forward_as_attachment_to = self.recipients(tree, at);
                },
                "RedirectToRecipients" => {
                    a.redirect_to = self.recipients(tree, at);
                },
                _ => {
                    unknown(&mut a.other, &node.name);
                }
            );
        }
        a
    }

    fn sent(&mut self, text: &str, side: Side, negation: &'static str) -> bool {
        let set = XmlBool::parse(text);
        if matches!(text, "false" | "0") && self.negated.is_none() {
            self.negated = Some(match side {
                Side::Condition => LossReason::Condition(negation),
                Side::Exception => LossReason::Exception(negation),
            });
        }
        set
    }

    fn recipients(&mut self, tree: &Tree, at: usize) -> Vec<GraphRecipient> {
        let mut out = Vec::new();
        for (at, _) in tree.children(at) {
            let address = tree
                .text(at, "EmailAddress")
                .filter(|text| !text.is_empty())
                .map(Box::<str>::from);
            if let Some(address) = &address
                && tree
                    .text(at, "RoutingType")
                    .is_some_and(|routing| routing.eq_ignore_ascii_case(LEGACY_ROUTING))
            {
                self.legacy.push(address.clone());
            }
            out.push(GraphRecipient {
                email_address: GraphEmailAddress { address },
            });
        }
        out
    }
}

impl OofSettings {
    pub fn parse(body: &[u8]) -> Result<OofSettings, EwsError> {
        ResponseMessage::ensure_success(body, "ResponseMessage")?;
        let mut xml = Trim::Keep.reader(body);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match xml.read_event_into(&mut buf)? {
                Event::Start(ref e)
                    if e.local_name()
                        .into_inner()
                        .eq_ignore_ascii_case("OofSettings") =>
                {
                    return Ok(OofSettings::from_tree(&Tree::read(&mut xml, e, false)?));
                }
                Event::Eof => {
                    return Err(EwsError::Malformed(
                        "GetUserOofSettings answered without OofSettings".to_owned(),
                    ));
                }
                _ => {}
            }
        }
    }

    fn from_tree(tree: &Tree) -> OofSettings {
        let state = hashify::map_ignore_case!(
            tree.text(0, "OofState").unwrap_or_default().as_bytes(),
            OofState,
            "Enabled" => OofState::Enabled,
            "Scheduled" => OofState::Scheduled,
        )
        .copied()
        .unwrap_or(OofState::Disabled);
        let audience = hashify::map_ignore_case!(
            tree.text(0, "ExternalAudience").unwrap_or_default().as_bytes(),
            OofAudience,
            "Known" => OofAudience::Known,
            "All" => OofAudience::All,
        )
        .copied()
        .unwrap_or(OofAudience::None);
        let window = (state == OofState::Scheduled)
            .then(|| tree.child(0, "Duration"))
            .flatten()
            .and_then(|(at, _)| {
                Some(OofWindow {
                    start: tree.text(at, "StartTime").filter(|t| !t.is_empty())?.into(),
                    end: tree.text(at, "EndTime").filter(|t| !t.is_empty())?.into(),
                })
            });
        let reply = |name| {
            tree.child(0, name)
                .and_then(|(at, _)| tree.child(at, "Message"))
                .map_or_else(Box::default, |(_, node)| Box::from(node.text.0.trim()))
        };
        OofSettings {
            state,
            audience,
            window,
            internal: reply("InternalReply"),
            external: reply("ExternalReply"),
        }
    }
}

fn unknown(other: &mut Map<String, Value>, name: &str) {
    other.insert(name.to_owned(), Value::Bool(true));
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../../vandelay-tests/unit/engine/src/exchange/ews/parse/rules/tests.rs"]
mod tests;
