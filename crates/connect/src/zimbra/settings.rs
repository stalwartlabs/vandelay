/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use time::{Date, Month, Time};
use vandelay_engine::import::{Keyed, SieveScriptRow};
use vandelay_engine::jmap::wire::vacation_response::VacationResponse;
use vandelay_engine::rules::{MailRuleRow, RawRules};
use vandelay_stalwart::provision::desired::EmailAddress;

use super::api::{Attrs, FALSE};
use super::sieve::{Account, Converted, Redirects, Tag};
use crate::dovecot::inventory::{Forward, LocalCopy};
use crate::model::{Loss, LossKind, Settings, SettingsRows};

const FORWARDING_NAME: &str = "Zimbra forwarding";
const ADMIN_FORWARDING_NAME: &str = "Zimbra admin forwarding";
const ADMIN_FORWARDING_ORIGIN: &str = "zimbra-admin-forward-";
const SCRIPT_NAME: &str = "zimbra";
const SCRIPT_ORIGIN: &str = "zimbraMailSieveScript";
const REPLY_INTERVAL: &str = "7d";
const BAD_TARGET: &str = "is not a valid address, so forwarding to it is not migrated";
const ADMIN_FORWARD_CARRIED: &str = "Zimbra admin forwarding (zimbraMailForwardingAddress, set by an administrator and hidden from the user): with forwarding on in the plan it becomes the user mail rule \"Zimbra admin forwarding\", which the user can see and delete on Stalwart, unless a rule loss for it says it is not migrated (for example when it names more addresses than the target forwards to); with forwarding off in the plan it is not migrated and the rule loss for \"Zimbra admin forwarding\" says so; targets:";
const FILTER_RULE: &str = "the Zimbra filter rule";
const LOCAL_DELIVERY_FORWARDED: &str = "Zimbra kept no local copy of incoming mail (zimbraPrefMailLocalDeliveryDisabled) and discarded it before its filters ran; on Stalwart the forwarding rules keep no copy either, but the migrated filters run on incoming mail; a forwarding rule naming more addresses than the target forwards to is not migrated (a rule loss says so), and without a forwarding rule Stalwart delivers incoming mail to the mailbox";
const LOCAL_DELIVERY_DISCARDED: &str = "Zimbra discarded all incoming mail for this account (zimbraPrefMailLocalDeliveryDisabled) and no forwarding is migrated; Stalwart delivers incoming mail to the mailbox";
const SCRIPT_UNPARSABLE: &str = "the Zimbra mail filters (zimbraMailSieveScript) are not migrated:";
const BAD_DATE: &str = "has an unreadable date, so the reply is migrated turned off:";
const OUT_OF_OFFICE: &str = "the Zimbra out-of-office reply";
const EXTERNAL_REPLY: &str = "the separate Zimbra out-of-office reply for external senders (zimbraPrefOutOfOfficeExternalReply) is not migrated; Stalwart sends one reply to everyone";
const SUPPRESS_EXTERNAL: &str = "the Zimbra setting that sends no out-of-office reply to external senders (zimbraPrefOutOfOfficeSuppressExternalReply) is not migrated; Stalwart replies to everyone";
const REPLY_INTERVAL_LOSS: &str =
    "the Zimbra out-of-office reply interval (zimbraPrefOutOfOfficeCacheDuration) is not migrated:";
const OUTGOING_FILTERS: &str = "the Zimbra outgoing mail filters (zimbraMailOutgoingSieveScript) are not migrated; Stalwart has no outgoing filters";
const IDENTITIES: &str = "Zimbra personas (identities) and signatures are not migrated; if this account has any, recreate them on Stalwart";

pub fn convert(address: &EmailAddress, attrs: &Attrs, tags: &[Tag], url: &str) -> Settings {
    let mut losses = Vec::new();
    let vacation = attrs.vacation(&mut losses);
    let local_delivery_disabled = Attrs::is(attrs.local_delivery_disabled.as_deref());
    let copy = if local_delivery_disabled {
        LocalCopy::None
    } else {
        LocalCopy::Kept
    };
    let mut forwarding: Vec<Keyed<MailRuleRow>> = Vec::new();
    let user_targets = attrs.forward.iter().flat_map(|value| value.split(','));
    if let Some(forward) = forward(address, user_targets, copy, &mut losses) {
        forwarding.extend(forward.rules(FORWARDING_NAME, &mut losses));
    }
    let admin_targets = attrs.admin_forward.iter().map(|target| &**target);
    if let Some(forward) = forward(address, admin_targets, copy, &mut losses) {
        let rules = forward.rules(ADMIN_FORWARDING_NAME, &mut losses);
        if !rules.is_empty() {
            let mut detail = String::from(ADMIN_FORWARD_CARRIED);
            for target in &forward.targets {
                let _ = write!(detail, " {}", target.as_str());
            }
            losses.push(Loss {
                kind: LossKind::Setting,
                detail: detail.into(),
            });
        }
        forwarding.reserve(rules.len());
        for (index, mut rule) in (0u32..).zip(rules) {
            let mut origin = String::from(ADMIN_FORWARDING_ORIGIN);
            let _ = write!(origin, "{index}");
            rule.origin = origin.into();
            forwarding.push(rule);
        }
    }
    if local_delivery_disabled {
        let detail = if forwarding.is_empty() {
            LOCAL_DELIVERY_DISCARDED
        } else {
            LOCAL_DELIVERY_FORWARDED
        };
        losses.push(Loss {
            kind: LossKind::Setting,
            detail: detail.into(),
        });
    }
    let redirects = if attrs.filter_forwarding.as_deref() == Some(FALSE) {
        Redirects::Kept
    } else {
        Redirects::Carried
    };
    let account = Account { tags, redirects };
    let sieve = filters(attrs.sieve.as_deref(), account, &mut losses);
    if present(attrs.outgoing_sieve.as_deref()) {
        losses.push(Loss {
            kind: LossKind::Rule,
            detail: OUTGOING_FILTERS.into(),
        });
    }
    for (script, attribute, effect) in [
        (
            &attrs.admin_sieve_before,
            "zimbraAdminSieveScriptBefore",
            "incoming",
        ),
        (
            &attrs.admin_sieve_after,
            "zimbraAdminSieveScriptAfter",
            "incoming",
        ),
        (
            &attrs.admin_outgoing_before,
            "zimbraAdminOutgoingSieveScriptBefore",
            "outgoing",
        ),
        (
            &attrs.admin_outgoing_after,
            "zimbraAdminOutgoingSieveScriptAfter",
            "outgoing",
        ),
    ] {
        if present(script.as_deref()) {
            losses.push(Loss::rule(format_args!(
                "the Zimbra administrator filter script {attribute}, which runs on this account's {effect} mail, is not migrated"
            )));
        }
    }
    losses.push(Loss {
        kind: LossKind::Setting,
        detail: IDENTITIES.into(),
    });
    Settings {
        rows: Some(SettingsRows {
            url: url.into(),
            identities: None,
            vacation: Some(vacation),
            rules: Some(RawRules::Empty),
            forwarding: Some(forwarding),
            sieve,
        }),
        losses,
    }
}

impl Attrs {
    fn vacation(&self, losses: &mut Vec<Loss>) -> VacationResponse {
        let from = reply_date(self.out_of_office_from.as_deref(), losses);
        let until = reply_date(self.out_of_office_until.as_deref(), losses);
        let readable = from.is_some() && until.is_some();
        let vacation = VacationResponse {
            is_enabled: readable && Attrs::is(self.out_of_office.as_deref()),
            from_date: from.flatten(),
            to_date: until.flatten(),
            text_body: self
                .out_of_office_reply
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned),
            ..VacationResponse::default()
        };
        if vacation.is_enabled {
            if Attrs::is(self.external_reply_enabled.as_deref()) {
                losses.push(Loss {
                    kind: LossKind::Setting,
                    detail: EXTERNAL_REPLY.into(),
                });
            }
            if Attrs::is(self.suppress_external.as_deref()) {
                losses.push(Loss {
                    kind: LossKind::Setting,
                    detail: SUPPRESS_EXTERNAL.into(),
                });
            }
            if let Some(interval) = self
                .reply_interval
                .as_deref()
                .map(str::trim)
                .filter(|interval| !interval.is_empty() && *interval != REPLY_INTERVAL)
            {
                losses.push(Loss::setting(format_args!(
                    "{REPLY_INTERVAL_LOSS} {interval}"
                )));
            }
        }
        vacation
    }
}

fn reply_date(value: Option<&str>, losses: &mut Vec<Loss>) -> Option<Option<String>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Some(None);
    };
    let date = utc_date(value);
    if date.is_none() {
        losses.push(Loss::setting(format_args!(
            "{OUT_OF_OFFICE} {BAD_DATE} {value:?}"
        )));
    }
    date.map(Some)
}

fn utc_date(value: &str) -> Option<String> {
    let value = value.strip_suffix(['Z', 'z'])?;
    let whole = value.split_once('.').map_or(value, |(whole, millis)| {
        if (1..=3).contains(&millis.len()) && millis.bytes().all(|b| b.is_ascii_digit()) {
            whole
        } else {
            ""
        }
    });
    let &[y0, y1, y2, y3, m0, m1, d0, d1, h0, h1, i0, i1, s0, s1] = whole.as_bytes() else {
        return None;
    };
    let year = i32::from(pair(y0, y1)?) * 100 + i32::from(pair(y2, y3)?);
    let month = Month::try_from(pair(m0, m1)?).ok()?;
    let date = Date::from_calendar_date(year, month, pair(d0, d1)?).ok()?;
    let time = Time::from_hms(pair(h0, h1)?, pair(i0, i1)?, pair(s0, s1)?).ok()?;
    let mut out = String::with_capacity(20);
    let _ = write!(
        out,
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        date.year(),
        u8::from(date.month()),
        date.day(),
        time.hour(),
        time.minute(),
        time.second()
    );
    Some(out)
}

fn pair(high: u8, low: u8) -> Option<u8> {
    (high.is_ascii_digit() && low.is_ascii_digit()).then(|| (high - b'0') * 10 + (low - b'0'))
}

fn forward<'a>(
    address: &EmailAddress,
    targets: impl Iterator<Item = &'a str>,
    copy: LocalCopy,
    losses: &mut Vec<Loss>,
) -> Option<Forward> {
    let mut parsed = Vec::new();
    for target in targets.map(str::trim).filter(|target| !target.is_empty()) {
        match EmailAddress::parse(target) {
            Ok(target) => parsed.push(target),
            Err(_) => losses.push(Loss::setting(format_args!(
                "Zimbra forwarding target {target:?} {BAD_TARGET}"
            ))),
        }
    }
    (!parsed.is_empty()).then(|| Forward {
        address: address.clone(),
        targets: parsed,
        copy,
    })
}

fn filters(
    script: Option<&str>,
    account: Account<'_>,
    losses: &mut Vec<Loss>,
) -> Option<Vec<Keyed<SieveScriptRow>>> {
    let Some(script) = script.filter(|script| present(Some(script))) else {
        return Some(Vec::new());
    };
    let converted = match Converted::from_script(script.as_bytes(), account) {
        Ok(converted) => converted,
        Err(error) => {
            losses.push(Loss::rule(format_args!("{SCRIPT_UNPARSABLE} {error}")));
            return None;
        }
    };
    losses.extend(converted.dropped.iter().map(|dropped| {
        Loss::rule(format_args!(
            "{FILTER_RULE} \"{}\" is not migrated: {}",
            dropped.rule, dropped.reason
        ))
    }));
    losses.extend(converted.notes.iter().map(|note| {
        Loss::rule(format_args!(
            "{FILTER_RULE} \"{}\" {}",
            note.rule, note.effect
        ))
    }));
    Some(
        converted
            .script
            .map(|content| Keyed {
                origin: SCRIPT_ORIGIN.into(),
                row: SieveScriptRow {
                    name: SCRIPT_NAME.into(),
                    is_active: true,
                    content,
                },
            })
            .into_iter()
            .collect(),
    )
}

fn present(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/zimbra/settings/tests.rs"]
mod tests;
