/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::parse::{
    AttachmentElement, Base64Content, GetAttachmentInline, ResponseMessage,
};
use crate::exchange::ews::xml::EwsRequest;

use super::items::ItemRunCtx;

const FALLBACK_MEDIA_TYPE: &str = "application/octet-stream";
const GET_ATTACHMENT_RESPONSE: &str = "GetAttachmentResponseMessage";
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
const VCARD_HEAD: &[u8] = b"BEGIN:VCARD";
const VCALENDAR_HEAD: &[u8] = b"BEGIN:VCALENDAR";
const VCARD_MEDIA_TYPE: &str = "text/vcard";
const VCALENDAR_MEDIA_TYPE: &str = "text/calendar";
const MESSAGE_MEDIA_TYPE: &str = "message/rfc822";

struct ItemMime<'a>(&'a [u8]);

impl ItemMime<'_> {
    fn media_type(&self) -> &'static str {
        let head = self
            .0
            .strip_prefix(UTF8_BOM)
            .unwrap_or(self.0)
            .trim_ascii_start();
        let starts = |prefix: &[u8]| {
            head.get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        };
        if starts(VCARD_HEAD) {
            VCARD_MEDIA_TYPE
        } else if starts(VCALENDAR_HEAD) {
            VCALENDAR_MEDIA_TYPE
        } else {
            MESSAGE_MEDIA_TYPE
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchedAttachment {
    pub attachment_id: String,
    pub bytes: Vec<u8>,
    pub media_type: String,
}

#[derive(Debug, Default)]
pub struct AttachmentBatch {
    pub files: Vec<FetchedAttachment>,
    pub failure: Option<EwsError>,
}

impl ItemRunCtx<'_> {
    pub fn fetch_attachment(&self, attachment_id: &str) -> Result<FetchedAttachment, EwsError> {
        let AttachmentBatch { mut files, failure } = self.fetch_attachments(&[attachment_id])?;
        files
            .pop()
            .filter(|file| !file.bytes.is_empty())
            .ok_or_else(|| {
                failure.unwrap_or_else(|| {
                    EwsError::Malformed(format!("attachment {attachment_id} is empty"))
                })
            })
    }

    pub fn fetch_attachments(&self, attachment_ids: &[&str]) -> Result<AttachmentBatch, EwsError> {
        if attachment_ids.is_empty() {
            return Ok(AttachmentBatch::default());
        }
        let mut out = Vec::with_capacity(attachment_ids.len());
        let mut failure = None;
        for chunk in attachment_ids.chunks(self.attachment_batch.max(1)) {
            let body = EwsRequest::GetAttachment { ids: chunk };
            let resp = self.client.call(self.url, &body)?;
            let mut unread = chunk.to_vec();
            for att in GetAttachmentInline::parse_all(&resp.body)? {
                let Some(content) = att.content_base64 else {
                    continue;
                };
                let bytes = Base64Content(&content).decode().map_err(|e| {
                    EwsError::Malformed(format!("attachment {}: base64: {e}", att.attachment_id))
                })?;
                let media_type = match att.kind {
                    AttachmentElement::Item if bytes.is_empty() => continue,
                    AttachmentElement::Item => ItemMime(&bytes).media_type().to_owned(),
                    _ if bytes.is_empty() && !content.is_empty() => continue,
                    _ => att
                        .content_type
                        .unwrap_or_else(|| FALLBACK_MEDIA_TYPE.to_owned()),
                };
                let Some(asked) = unread.iter().position(|id| *id == att.attachment_id) else {
                    continue;
                };
                unread.swap_remove(asked);
                out.push(FetchedAttachment {
                    attachment_id: att.attachment_id,
                    bytes,
                    media_type,
                });
            }
            if !unread.is_empty() && failure.is_none() {
                let refused = ResponseMessage::parse_all(&resp.body, GET_ATTACHMENT_RESPONSE)?
                    .iter()
                    .find_map(ResponseMessage::failure);
                failure = Some(refused.unwrap_or_else(|| {
                    EwsError::Malformed(format!(
                        "{} of {} attachments were not returned with content",
                        unread.len(),
                        chunk.len()
                    ))
                }));
            }
        }
        Ok(AttachmentBatch {
            files: out,
            failure,
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/ews/attachments/tests.rs"]
mod tests;
