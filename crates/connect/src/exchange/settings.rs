/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use vandelay_engine::exchange::date::WireDate;
use vandelay_engine::exchange::ews::parse::{
    InboxRule, OofAudience, OofSettings, OofState, OofWindow,
};
use vandelay_engine::exchange::ews::types::ResponseCode;
use vandelay_engine::exchange::ews::xml::EwsRequest;
use vandelay_engine::exchange::ews::{EwsClient, EwsError};
use vandelay_engine::import::Keyed;
use vandelay_engine::jmap::wire::vacation_response::VacationResponse;
use vandelay_engine::rules::{self, ForwardCopy, MailRuleRow, RuleCaps};

use super::directory::{Forward, rule_loss};
use super::refused;
use crate::error::ConnectError;
use crate::model::{Loss, LossKind};
use crate::reply::{AutoReply, ReplyAudience, ReplyStatus, ReplyWindow};

const UTC: &str = "Etc/UTC";
const SCHEMA_VALIDATION: &str = "ErrorSchemaValidation";
const RULES_VERSION: &str = "the inbox rules are not migrated: GetInboxRules, which needs Exchange 2010 SP1 or later, was refused with";
const NO_DIRECTORY: &str = "inbox rules name recipients inside the organisation by their Exchange address, which only Active Directory resolves; the plan has an account list instead of an ldap table, so rules with such a recipient in a condition, or that also delete the message, are not migrated, and other rules lose those recipients";
const FORWARDING_ORIGIN: &str = "forwarding";
const FORWARDING_NAME: &str = "Exchange forwarding";
const FORWARDING_LOSS: &str = "Exchange forwarding to";

pub(super) fn vacation(
    client: &EwsClient,
    url: &str,
    address: &str,
    losses: &mut Vec<Loss>,
) -> Result<VacationResponse, ConnectError> {
    let answer = client
        .call(url, &EwsRequest::GetUserOofSettings { mailbox: address })
        .and_then(|answer| OofSettings::parse(&answer.body))
        .map_err(|error| refused(address, error))?;
    Ok(reply(answer).vacation(losses))
}

pub(super) fn reply(oof: OofSettings) -> AutoReply {
    let status = match oof.state {
        OofState::Disabled => ReplyStatus::Disabled,
        OofState::Enabled => ReplyStatus::Enabled,
        OofState::Scheduled => ReplyStatus::Scheduled,
    };
    let window = oof.window.and_then(|OofWindow { start, end }| {
        Some(ReplyWindow {
            from: WireDate(&start).utc_in(UTC)?,
            to: WireDate(&end).utc_in(UTC)?,
        })
    });
    AutoReply {
        status,
        audience: match oof.audience {
            OofAudience::None => ReplyAudience::Internal,
            OofAudience::Known => ReplyAudience::Contacts,
            OofAudience::All => ReplyAudience::All,
        },
        internal: Some(oof.internal.into_string()),
        external: Some(oof.external.into_string()),
        window,
    }
}

pub(super) fn inbox_rules(
    client: &EwsClient,
    url: &str,
    address: &str,
    losses: &mut Vec<Loss>,
) -> Result<Option<Vec<InboxRule>>, ConnectError> {
    match client
        .call(url, &EwsRequest::GetInboxRules { mailbox: address })
        .and_then(|answer| InboxRule::parse(&answer.body))
    {
        Ok(parsed) => Ok(Some(parsed)),
        Err(EwsError::SoapFault { code, .. } | EwsError::Response { code, .. })
            if unserved(&code) =>
        {
            let mut detail = String::with_capacity(RULES_VERSION.len() + 40);
            let _ = write!(detail, "{RULES_VERSION} {code}");
            losses.push(rule_loss(detail));
            Ok(None)
        }
        Err(error) => Err(refused(address, error)),
    }
}

fn unserved(code: &ResponseCode) -> bool {
    match code {
        ResponseCode::InvalidRequest
        | ResponseCode::InvalidServerVersion
        | ResponseCode::IncorrectSchemaVersion => true,
        ResponseCode::Other(name) => name == SCHEMA_VALIDATION,
        _ => false,
    }
}

pub(super) fn legacy_recipients(parsed: &[InboxRule]) -> Vec<&str> {
    let mut dns: Vec<&str> = parsed
        .iter()
        .flat_map(|rule| rule.legacy.iter().map(AsRef::as_ref))
        .collect();
    dns.sort_unstable();
    dns.dedup();
    dns
}

pub(super) fn no_directory() -> Loss {
    rule_loss(NO_DIRECTORY.into())
}

impl Forward {
    pub(super) fn rules(&self, losses: &mut Vec<Loss>) -> Vec<Keyed<MailRuleRow>> {
        let copy = if self.keep_copy {
            ForwardCopy::Keep
        } else {
            ForwardCopy::None
        };
        let converted = rules::forwarding(
            FORWARDING_ORIGIN,
            FORWARDING_NAME,
            &[&self.address],
            copy,
            RuleCaps::UNCAPPED,
        );
        for lost in &converted.losses {
            losses.push(Loss::forwarding(
                LossKind::Rule,
                FORWARDING_LOSS,
                &[&self.address],
                lost,
            ));
        }
        converted.rules
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/exchange/settings/tests.rs"]
mod tests;
