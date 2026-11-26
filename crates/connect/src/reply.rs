/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use vandelay_engine::jmap::wire::vacation_response::VacationResponse;

use crate::model::{Loss, LossKind};

const NBSP_NAMED: &str = "&nbsp;";
const NBSP_NUMERIC: &str = "&#160;";
pub(crate) const REPLY_SCHEDULE: &str =
    "the automatic reply schedule could not be read; the reply is migrated turned off";
pub(crate) const REPLY_INTERNAL: &str = "the automatic reply was limited to senders inside the organisation on the source; Stalwart cannot limit it, so it was migrated turned off; turn it on to reply to every sender";
pub(crate) const REPLY_CONTACTS: &str = "the automatic reply was limited to senders inside the organisation and external senders in the contacts on the source; Stalwart cannot limit it, so it was migrated turned off; turn it on to reply to every sender";
pub(crate) const REPLY_AUDIENCE: &str = "the automatic reply was limited to an audience vandelay does not recognise on the source; Stalwart cannot limit it, so it was migrated turned off; turn it on to reply to every sender";
pub(crate) const REPLY_EXTERNAL: &str = "the automatic reply had separate internal and external messages; Stalwart sends the external one to every sender";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyStatus {
    Disabled,
    Enabled,
    Scheduled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyAudience {
    Internal,
    Contacts,
    All,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplyWindow {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone)]
pub(crate) struct AutoReply {
    pub status: ReplyStatus,
    pub audience: ReplyAudience,
    pub internal: Option<String>,
    pub external: Option<String>,
    pub window: Option<ReplyWindow>,
}

impl AutoReply {
    pub(crate) fn vacation(self, losses: &mut Vec<Loss>) -> VacationResponse {
        let internal = self.internal.filter(|m| has_text(m));
        let external = self.external.filter(|m| has_text(m));
        let mut vacation = VacationResponse {
            is_enabled: self.status != ReplyStatus::Disabled,
            ..VacationResponse::default()
        };
        let limited = match self.audience {
            ReplyAudience::Internal => Some(REPLY_INTERNAL),
            _ if external.is_none() && internal.is_some() => Some(REPLY_INTERNAL),
            ReplyAudience::Contacts => Some(REPLY_CONTACTS),
            ReplyAudience::Unknown => Some(REPLY_AUDIENCE),
            ReplyAudience::All => None,
        };
        vacation.html_body = match self.audience {
            ReplyAudience::Internal => internal,
            ReplyAudience::Contacts | ReplyAudience::All | ReplyAudience::Unknown => {
                if vacation.is_enabled
                    && limited.is_none()
                    && internal.is_some()
                    && internal != external
                {
                    losses.push(setting(REPLY_EXTERNAL));
                }
                external.or(internal)
            }
        };
        if !vacation.is_enabled {
            return vacation;
        }
        let mut schedule_lost = false;
        if self.status == ReplyStatus::Scheduled {
            match self.window {
                Some(ReplyWindow { from, to }) => {
                    vacation.from_date = Some(from);
                    vacation.to_date = Some(to);
                }
                None => schedule_lost = true,
            }
        }
        let schedule = schedule_lost.then_some(REPLY_SCHEDULE);
        for detail in limited.into_iter().chain(schedule) {
            losses.push(setting(detail));
            vacation.is_enabled = false;
        }
        vacation
    }
}

fn has_text(html: &str) -> bool {
    html.split('<').enumerate().any(|(index, part)| {
        let text = match index {
            0 => part,
            _ => part.split_once('>').map_or("", |(_, text)| text),
        };
        visible(text)
    })
}

fn visible(mut text: &str) -> bool {
    loop {
        text = text.trim_start();
        match text
            .strip_prefix(NBSP_NAMED)
            .or_else(|| text.strip_prefix(NBSP_NUMERIC))
        {
            Some(rest) => text = rest,
            None => return !text.is_empty(),
        }
    }
}

pub(crate) fn setting(detail: &str) -> Loss {
    Loss {
        kind: LossKind::Setting,
        detail: detail.into(),
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/connect/src/reply/tests.rs"]
mod tests;
