/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io::BufRead;

use quick_xml::NsReader;
use quick_xml::events::Event;

use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::parse::{Attrs, Ns, TextBuf, Trim, XmlBool};
use crate::net::xml::Entity;

#[derive(Debug, Clone, Default)]
pub struct RawAttachmentRef {
    pub attachment_id: String,
    pub name: Option<String>,
    pub content_type: Option<String>,
    pub is_contact_photo: bool,
    pub kind: AttachmentElement,
    pub long_path: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct GetAttachmentInline {
    pub attachment_id: String,
    pub name: Option<String>,
    pub content_type: Option<String>,
    pub is_contact_photo: bool,
    pub kind: AttachmentElement,
    pub content_base64: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AttachmentElement {
    #[default]
    File,
    Item,
    Reference,
}

impl AttachmentElement {
    pub fn label(self) -> &'static str {
        match self {
            AttachmentElement::File => "file attachment",
            AttachmentElement::Item => "item attachment",
            AttachmentElement::Reference => "reference attachment",
        }
    }
}

#[derive(Clone, Copy)]
enum AttachmentField {
    Attachment(AttachmentElement),
    AttachmentId,
    Name,
    ContentType,
    IsContactPhoto,
    Content,
    MimeContent,
    AttachLongPathName,
}

#[derive(Clone, Copy)]
enum AttachmentText {
    Name,
    ContentType,
    IsContactPhoto,
    Content,
    LongPath,
}

impl AttachmentField {
    fn parse(local: &str) -> Option<AttachmentField> {
        hashify::map_ignore_case!(
            local.as_bytes(),
            AttachmentField,
            "FileAttachment" => AttachmentField::Attachment(AttachmentElement::File),
            "ItemAttachment" => AttachmentField::Attachment(AttachmentElement::Item),
            "AttachmentId" => AttachmentField::AttachmentId,
            "Name" => AttachmentField::Name,
            "ContentType" => AttachmentField::ContentType,
            "IsContactPhoto" => AttachmentField::IsContactPhoto,
            "Content" => AttachmentField::Content,
            "MimeContent" => AttachmentField::MimeContent,
            "AttachLongPathName" => AttachmentField::AttachLongPathName,
        )
        .copied()
    }
}

impl RawAttachmentRef {
    pub(super) fn read<R: BufRead>(
        xml: &mut NsReader<R>,
        element: AttachmentElement,
    ) -> Result<RawAttachmentRef, EwsError> {
        let mut att = RawAttachmentRef {
            kind: element,
            ..RawAttachmentRef::default()
        };
        let mut buf = Vec::new();
        let mut depth: u32 = 1;
        let mut current: Option<AttachmentText> = None;
        let mut cur = TextBuf::default();
        loop {
            buf.clear();
            let (ns, ev) = xml.read_resolved_event_into(&mut buf)?;
            match ev {
                Event::Start(ref e) | Event::Empty(ref e) => {
                    let is_empty = matches!(ev, Event::Empty(_));
                    if !is_empty {
                        depth += 1;
                    }
                    if Ns::of(&ns) == Ns::Types {
                        cur.0.clear();
                        match AttachmentField::parse(e.local_name().into_inner()) {
                            Some(AttachmentField::AttachmentId) => {
                                if let Some(v) = Attrs(e).value("Id") {
                                    att.attachment_id = v;
                                }
                            }
                            Some(AttachmentField::Name) => current = Some(AttachmentText::Name),
                            Some(AttachmentField::ContentType) => {
                                current = Some(AttachmentText::ContentType);
                            }
                            Some(AttachmentField::IsContactPhoto) => {
                                current = Some(AttachmentText::IsContactPhoto);
                            }
                            Some(AttachmentField::AttachLongPathName) => {
                                current = Some(AttachmentText::LongPath);
                            }
                            _ => current = None,
                        }
                    }
                    if is_empty {
                        current = None;
                    }
                }
                Event::End(_) => {
                    if let Some(field) = current.take() {
                        let text = cur.take();
                        match field {
                            AttachmentText::Name => att.name = Some(text),
                            AttachmentText::ContentType => att.content_type = Some(text),
                            AttachmentText::IsContactPhoto => {
                                att.is_contact_photo = XmlBool::parse(&text);
                            }
                            AttachmentText::LongPath => att.long_path = Some(text),
                            AttachmentText::Content => {}
                        }
                    }
                    cur.0.clear();
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Event::Text(ref t) => cur.0.push_str(t),
                Event::CData(ref c) => cur.0.push_str(c),
                Event::GeneralRef(ref g) => cur.push_ref(g),
                Event::Eof => break,
                _ => {}
            }
        }
        Ok(att)
    }
}

impl GetAttachmentInline {
    pub fn parse_all(body: &[u8]) -> Result<Vec<GetAttachmentInline>, EwsError> {
        let mut xml = Trim::Text.reader(body);
        let mut buf = Vec::new();
        let mut out: Vec<GetAttachmentInline> = Vec::new();
        let mut current: Option<GetAttachmentInline> = None;
        let mut text_target: Option<AttachmentText> = None;
        let mut depth = 0usize;
        let mut opened = 0usize;
        loop {
            buf.clear();
            let (ns, ev) = xml.read_resolved_event_into(&mut buf)?;
            match ev {
                Event::Start(ref e) | Event::Empty(ref e) => {
                    let is_empty = matches!(ev, Event::Empty(_));
                    let level = depth + 1;
                    if !is_empty {
                        depth = level;
                    }
                    text_target = None;
                    if Ns::of(&ns) == Ns::Types {
                        let field = AttachmentField::parse(e.local_name().into_inner());
                        if let Some(cur) = current.as_mut() {
                            if level == opened + 1 {
                                text_target = match field {
                                    Some(AttachmentField::AttachmentId) => {
                                        if let Some(v) = Attrs(e).value("Id") {
                                            cur.attachment_id = v;
                                        }
                                        None
                                    }
                                    Some(AttachmentField::Name) => Some(AttachmentText::Name),
                                    Some(AttachmentField::ContentType) => {
                                        Some(AttachmentText::ContentType)
                                    }
                                    Some(AttachmentField::IsContactPhoto) => {
                                        Some(AttachmentText::IsContactPhoto)
                                    }
                                    Some(AttachmentField::Content)
                                        if cur.kind == AttachmentElement::File =>
                                    {
                                        cur.content_base64.get_or_insert_with(String::new);
                                        Some(AttachmentText::Content)
                                    }
                                    _ => None,
                                };
                            } else if level == opened + 2
                                && cur.kind == AttachmentElement::Item
                                && let Some(AttachmentField::MimeContent) = field
                            {
                                cur.content_base64.get_or_insert_with(String::new);
                                text_target = Some(AttachmentText::Content);
                            }
                        } else if let Some(AttachmentField::Attachment(kind)) = field
                            && !is_empty
                        {
                            current = Some(GetAttachmentInline {
                                kind,
                                ..GetAttachmentInline::default()
                            });
                            opened = level;
                        }
                    }
                    if is_empty {
                        text_target = None;
                    }
                }
                Event::End(_) => {
                    if depth == opened
                        && let Some(att) = current.take()
                    {
                        out.push(att);
                    }
                    depth = depth.saturating_sub(1);
                    text_target = None;
                }
                Event::Text(ref t) => GetAttachmentInline::push_text(&mut current, text_target, t),
                Event::CData(ref c) => GetAttachmentInline::push_text(&mut current, text_target, c),
                Event::GeneralRef(ref g) => {
                    if let (Some(cur), Some(c)) = (current.as_mut(), Entity::from_ref(g)) {
                        match text_target {
                            Some(AttachmentText::Name) => {
                                cur.name.get_or_insert_with(String::new).push(c);
                            }
                            Some(AttachmentText::ContentType) => {
                                cur.content_type.get_or_insert_with(String::new).push(c);
                            }
                            Some(AttachmentText::Content) => {
                                cur.content_base64.get_or_insert_with(String::new).push(c);
                            }
                            Some(AttachmentText::IsContactPhoto | AttachmentText::LongPath)
                            | None => {}
                        }
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        Ok(out)
    }

    fn push_text(
        current: &mut Option<GetAttachmentInline>,
        target: Option<AttachmentText>,
        text: &str,
    ) {
        let Some(cur) = current.as_mut() else {
            return;
        };
        match target {
            Some(AttachmentText::Name) => {
                cur.name.get_or_insert_with(String::new).push_str(text);
            }
            Some(AttachmentText::ContentType) => {
                cur.content_type
                    .get_or_insert_with(String::new)
                    .push_str(text);
            }
            Some(AttachmentText::IsContactPhoto) => cur.is_contact_photo = XmlBool::parse(text),
            Some(AttachmentText::Content) => {
                cur.content_base64
                    .get_or_insert_with(String::new)
                    .push_str(text);
            }
            Some(AttachmentText::LongPath) | None => {}
        }
    }
}
