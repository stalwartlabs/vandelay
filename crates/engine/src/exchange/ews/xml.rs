/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use crate::exchange::ews::types::{DistinguishedFolderId, FolderId, ItemId, ServerVersion};
use crate::net::xml::XmlEscape;

#[derive(Debug, Clone, Copy)]
pub enum FolderRef<'a> {
    Distinguished(DistinguishedFolderId),
    DistinguishedIn(DistinguishedFolderId, &'a str),
    Concrete(&'a FolderId),
}

impl<'a> FolderRef<'a> {
    pub fn distinguished(id: DistinguishedFolderId, mailbox: Option<&'a str>) -> FolderRef<'a> {
        match mailbox {
            Some(mailbox) => FolderRef::DistinguishedIn(id, mailbox),
            None => FolderRef::Distinguished(id),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum FolderShape {
    IdOnly,
}

impl FolderShape {
    fn as_str(self) -> &'static str {
        match self {
            FolderShape::IdOnly => "IdOnly",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Traversal {
    Shallow,
    Deep,
}

impl Traversal {
    fn as_str(self) -> &'static str {
        match self {
            Traversal::Shallow => "Shallow",
            Traversal::Deep => "Deep",
        }
    }
}

const ITEM_CLASS_PROPERTY: &str =
    "<t:AdditionalProperties><t:FieldURI FieldURI=\"item:ItemClass\"/></t:AdditionalProperties>";

const FIND_FOLDER_PROPERTIES: &str = "<t:BaseShape>Default</t:BaseShape>\
     <t:AdditionalProperties>\
     <t:FieldURI FieldURI=\"folder:FolderClass\"/>\
     <t:FieldURI FieldURI=\"folder:DisplayName\"/>\
     <t:FieldURI FieldURI=\"folder:ParentFolderId\"/>\
     <t:FieldURI FieldURI=\"folder:TotalCount\"/>\
     <t:FieldURI FieldURI=\"folder:ChildFolderCount\"/>\
     <t:ExtendedFieldURI PropertyTag=\"0x10F4\" PropertyType=\"Boolean\"/>\
     </t:AdditionalProperties>";

const MESSAGE_SHAPE_HEAD: &str = "<t:BaseShape>IdOnly</t:BaseShape>\
     <t:IncludeMimeContent>true</t:IncludeMimeContent>\
     <t:BodyType>Best</t:BodyType>\
     <t:AdditionalProperties>\
     <t:FieldURI FieldURI=\"item:DateTimeReceived\"/>\
     <t:FieldURI FieldURI=\"message:IsRead\"/>\
     <t:FieldURI FieldURI=\"item:IsDraft\"/>\
     <t:FieldURI FieldURI=\"item:Categories\"/>\
     <t:FieldURI FieldURI=\"item:ParentFolderId\"/>";

const SORT_BY_CREATION: &str = "<m:SortOrder><t:FieldOrder Order=\"Ascending\">\
     <t:FieldURI FieldURI=\"item:DateTimeCreated\"/></t:FieldOrder></m:SortOrder>";

const REQUEST_CAPACITY: usize = 512;
const ITEM_ID_CAPACITY: usize = 128;
const SHORT_ID_CAPACITY: usize = 64;

#[derive(Debug, Clone, Copy)]
pub enum ItemShape {
    Message,
    CalendarItem,
    Contact,
}

#[derive(Debug, Clone, Copy)]
pub enum EwsRequest<'a> {
    FindFolder {
        parent: FolderRef<'a>,
        traversal: Traversal,
        offset: u32,
        page_size: u32,
    },
    GetFolder {
        folders: &'a [FolderRef<'a>],
        shape: FolderShape,
    },
    FindItem {
        parent: FolderRef<'a>,
        traversal: Traversal,
        offset: u32,
        page_size: u32,
    },
    SyncFolderItems {
        folder: &'a FolderId,
        sync_state: &'a str,
        max_changes: u32,
        version: ServerVersion,
    },
    GetItem {
        shape: ItemShape,
        ids: &'a [ItemId],
        version: ServerVersion,
    },
    GetAttachment {
        ids: &'a [&'a str],
    },
    GetInboxRules {
        mailbox: &'a str,
    },
    GetUserOofSettings {
        mailbox: &'a str,
    },
}

impl EwsRequest<'_> {
    pub fn operation(&self) -> &'static str {
        match self {
            EwsRequest::FindFolder { .. } => "FindFolder",
            EwsRequest::GetFolder { .. } => "GetFolder",
            EwsRequest::FindItem { .. } => "FindItem",
            EwsRequest::SyncFolderItems { .. } => "SyncFolderItems",
            EwsRequest::GetItem { .. } => "GetItem",
            EwsRequest::GetAttachment { .. } => "GetAttachment",
            EwsRequest::GetInboxRules { .. } => "GetInboxRules",
            EwsRequest::GetUserOofSettings { .. } => "GetUserOofSettings",
        }
    }

    pub fn size_hint(&self) -> usize {
        REQUEST_CAPACITY
            + match self {
                EwsRequest::GetItem { ids, .. } => ids.len() * ITEM_ID_CAPACITY,
                EwsRequest::GetFolder { folders, .. } => folders.len() * SHORT_ID_CAPACITY,
                EwsRequest::GetAttachment { ids } => ids.len() * SHORT_ID_CAPACITY,
                _ => 0,
            }
    }

    pub fn body(&self) -> String {
        let mut out = String::with_capacity(self.size_hint());
        self.write_into(&mut out);
        out
    }

    pub fn write_into(&self, out: &mut String) {
        match *self {
            EwsRequest::FindFolder {
                parent,
                traversal,
                offset,
                page_size,
            } => {
                let _ = write!(
                    out,
                    "<m:FindFolder Traversal=\"{}\"><m:FolderShape>{FIND_FOLDER_PROPERTIES}</m:FolderShape>\
                     <m:IndexedPageFolderView MaxEntriesReturned=\"{page_size}\" Offset=\"{offset}\" BasePoint=\"Beginning\"/>\
                     <m:ParentFolderIds>",
                    traversal.as_str()
                );
                parent.write_into(out);
                out.push_str("</m:ParentFolderIds></m:FindFolder>");
            }
            EwsRequest::GetFolder { folders, shape } => {
                let _ = write!(
                    out,
                    "<m:GetFolder><m:FolderShape><t:BaseShape>{}</t:BaseShape></m:FolderShape><m:FolderIds>",
                    shape.as_str()
                );
                for folder in folders {
                    folder.write_into(out);
                }
                out.push_str("</m:FolderIds></m:GetFolder>");
            }
            EwsRequest::FindItem {
                parent,
                traversal,
                offset,
                page_size,
            } => {
                let _ = write!(
                    out,
                    "<m:FindItem Traversal=\"{}\"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>{ITEM_CLASS_PROPERTY}</m:ItemShape>\
                     <m:IndexedPageItemView MaxEntriesReturned=\"{page_size}\" Offset=\"{offset}\" BasePoint=\"Beginning\"/>\
                     {SORT_BY_CREATION}<m:ParentFolderIds>",
                    traversal.as_str()
                );
                parent.write_into(out);
                out.push_str("</m:ParentFolderIds></m:FindItem>");
            }
            EwsRequest::SyncFolderItems {
                folder,
                sync_state,
                max_changes,
                version,
            } => {
                out.push_str("<m:SyncFolderItems><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>");
                out.push_str(ITEM_CLASS_PROPERTY);
                out.push_str("</m:ItemShape><m:SyncFolderId>");
                folder.write_into(out);
                let _ = write!(
                    out,
                    "</m:SyncFolderId><m:SyncState>{}</m:SyncState><m:MaxChangesReturned>{max_changes}</m:MaxChangesReturned>",
                    XmlEscape(sync_state)
                );
                if version >= ServerVersion::Exchange2010 {
                    out.push_str("<m:SyncScope>NormalItems</m:SyncScope>");
                }
                out.push_str("</m:SyncFolderItems>");
            }
            EwsRequest::GetItem {
                shape,
                ids,
                version,
            } => {
                out.push_str("<m:GetItem><m:ItemShape>");
                shape.write_into(out, version);
                out.push_str("</m:ItemShape><m:ItemIds>");
                for id in ids {
                    id.write_into(out);
                }
                out.push_str("</m:ItemIds></m:GetItem>");
            }
            EwsRequest::GetAttachment { ids } => {
                out.push_str(
                    "<m:GetAttachment><m:AttachmentShape>\
                     <t:IncludeMimeContent>true</t:IncludeMimeContent>\
                     <t:BodyType>Best</t:BodyType>\
                     </m:AttachmentShape><m:AttachmentIds>",
                );
                for id in ids {
                    let _ = write!(out, "<t:AttachmentId Id=\"{}\"/>", XmlEscape(id));
                }
                out.push_str("</m:AttachmentIds></m:GetAttachment>");
            }
            EwsRequest::GetInboxRules { mailbox } => {
                let _ = write!(
                    out,
                    "<m:GetInboxRules><m:MailboxSmtpAddress>{}</m:MailboxSmtpAddress></m:GetInboxRules>",
                    XmlEscape(mailbox)
                );
            }
            EwsRequest::GetUserOofSettings { mailbox } => {
                let _ = write!(
                    out,
                    "<m:GetUserOofSettingsRequest><t:Mailbox><t:Address>{}</t:Address></t:Mailbox></m:GetUserOofSettingsRequest>",
                    XmlEscape(mailbox)
                );
            }
        }
    }
}

impl ItemShape {
    fn write_into(self, out: &mut String, version: ServerVersion) {
        match self {
            ItemShape::Message => {
                out.push_str(MESSAGE_SHAPE_HEAD);
                if version >= ServerVersion::Exchange2013 {
                    out.push_str("<t:FieldURI FieldURI=\"item:Flag\"/>");
                } else {
                    out.push_str(
                        "<t:ExtendedFieldURI PropertyTag=\"0x1090\" PropertyType=\"Integer\"/>",
                    );
                }
                out.push_str("</t:AdditionalProperties>");
            }
            ItemShape::CalendarItem => {
                out.push_str(
                    "<t:BaseShape>IdOnly</t:BaseShape><t:BodyType>Best</t:BodyType><t:AdditionalProperties>",
                );
                for field in CALENDAR_FIELDS {
                    let _ = write!(out, "<t:FieldURI FieldURI=\"{field}\"/>");
                }
                if version >= ServerVersion::Exchange2010 {
                    out.push_str("<t:FieldURI FieldURI=\"calendar:StartTimeZone\"/>");
                    out.push_str("<t:FieldURI FieldURI=\"calendar:EndTimeZone\"/>");
                }
                out.push_str("</t:AdditionalProperties>");
            }
            ItemShape::Contact => out.push_str("<t:BaseShape>AllProperties</t:BaseShape>"),
        }
    }
}

const CALENDAR_FIELDS: &[&str] = &[
    "calendar:UID",
    "calendar:RecurrenceId",
    "calendar:Start",
    "calendar:End",
    "calendar:OriginalStart",
    "calendar:IsAllDayEvent",
    "calendar:LegacyFreeBusyStatus",
    "calendar:Location",
    "calendar:IsRecurring",
    "calendar:CalendarItemType",
    "calendar:Organizer",
    "calendar:RequiredAttendees",
    "calendar:OptionalAttendees",
    "calendar:Resources",
    "calendar:IsOnlineMeeting",
    "calendar:MeetingWorkspaceUrl",
    "calendar:NetShowUrl",
    "calendar:MyResponseType",
    "item:ReminderIsSet",
    "item:ReminderMinutesBeforeStart",
    "calendar:Recurrence",
    "calendar:ModifiedOccurrences",
    "calendar:DeletedOccurrences",
    "calendar:Duration",
    "item:Subject",
    "item:Body",
    "item:Categories",
    "item:Sensitivity",
    "item:Attachments",
    "item:DateTimeCreated",
    "item:LastModifiedTime",
    "item:ParentFolderId",
];

impl FolderId {
    fn write_into(&self, out: &mut String) {
        let _ = write!(out, "<t:FolderId Id=\"{}\"", XmlEscape(&self.id));
        if !self.change_key.is_empty() {
            let _ = write!(out, " ChangeKey=\"{}\"", XmlEscape(&self.change_key));
        }
        out.push_str("/>");
    }
}

impl ItemId {
    fn write_into(&self, out: &mut String) {
        let _ = write!(out, "<t:ItemId Id=\"{}\"", XmlEscape(&self.id));
        if !self.change_key.is_empty() {
            let _ = write!(out, " ChangeKey=\"{}\"", XmlEscape(&self.change_key));
        }
        out.push_str("/>");
    }
}

impl FolderRef<'_> {
    fn write_into(self, out: &mut String) {
        match self {
            FolderRef::Distinguished(d) => {
                let _ = write!(out, "<t:DistinguishedFolderId Id=\"{}\"/>", d.as_str());
            }
            FolderRef::DistinguishedIn(d, mailbox) => {
                let _ = write!(
                    out,
                    "<t:DistinguishedFolderId Id=\"{}\"><t:Mailbox><t:EmailAddress>{}</t:EmailAddress></t:Mailbox></t:DistinguishedFolderId>",
                    d.as_str(),
                    XmlEscape(mailbox)
                );
            }
            FolderRef::Concrete(f) => f.write_into(out),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/ews/xml/tests.rs"]
mod tests;
