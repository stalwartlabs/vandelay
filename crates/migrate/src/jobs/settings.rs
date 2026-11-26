/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::path::Path;

use time::OffsetDateTime;
use vandelay_connect::model::{Configured, Loss, LossKind, Principal, SettingsRows};
use vandelay_engine::archive::Archive;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::import::{Import, Keyed, SettingsImport};
use vandelay_engine::jmap::wire::vacation_response::{TargetFit, VacationResponse};
use vandelay_engine::logging::Logger;
use vandelay_engine::rules::{LossEffect, LossReason, MailRuleRow, RawRules, RuleCaps, RuleLoss};
use vandelay_engine::sync::{RunMode, RunOutcome, Summary};
use vandelay_engine::types::ObjectType;
use vandelay_stalwart::client::XClient;

use super::AccountId;
use super::stalwart_error;
use crate::plan::DataPlan;
use crate::runner::{JobCtx, SecretError, TargetConnectError};
use crate::state::losses::record_losses;

const SIEVE_VACATION: &str = "the vacation response of this source is part of its Sieve scripts; with sieve off it is not copied";
pub(super) const VACATION_TOO_LARGE: &str = "the vacation response is over Stalwart's size limits";
const FOLDER_FAILED: &str = "a mail folder failed to import";
const RULES_UNREAD: &str = "the source's other mail rules could not be read";
const FORWARDING_UNREAD: &str = "the source's forwarding setting could not be read";
const FORWARDING_OFF: &str = "forwarding is off in the plan";
const RULES_OFF: &str = "the source's mail rules: not migrated this run, rules are off in the plan";

pub(super) fn import_settings(
    ctx: &JobCtx,
    id: AccountId,
    principal: &Principal,
    archive: &Path,
    mode: RunMode,
    mail: &Summary,
    sieve: SieveImport,
) -> Result<Option<RunOutcome>, Error> {
    let settings = ctx.with_source(|connector, cx| connector.settings(principal, cx))?;
    let mut losses = settings.losses;
    losses.extend(sieve.vacation_loss(&ctx.plan.data, settings.rows.as_ref()));
    let Some(mut rows) = settings.rows else {
        ctx.record_losses(id, losses)?;
        return Ok(None);
    };
    ctx.cancel.check()?;
    let data = &ctx.plan.data;
    let ReadRules { rules, opened } =
        data.read_rules(&mut rows, mail, archive, mode, &mut losses)?;
    let mut import = data.settings_import(rows, rules, principal.address.as_str());
    losses.extend(import.vacation.as_ref().and_then(vacation_size_loss));
    if let Some(rules) = import.rules.as_mut()
        && rules.iter().any(|rule| rule.row.redirects() > 0)
    {
        let caps = ctx.target_caps()?;
        drop_over_cap(rules, caps, &mut losses);
        losses.extend(redirect_loss(Some(rules.as_slice()), caps));
    }
    ctx.record_losses(id, losses)?;
    ctx.cancel.check()?;
    let mut options = ctx.run_options(archive.to_path_buf(), &[]);
    options.mode = mode;
    Ok(Some(match opened {
        Some(opened) => import.run_on(opened, options),
        None => import.run(options),
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SieveImport {
    Present,
    Absent,
}

impl SieveImport {
    pub(super) fn of(imports: &[Configured]) -> Self {
        if imports
            .iter()
            .any(|configured| matches!(configured.import, Import::ManageSieve(_)))
        {
            Self::Present
        } else {
            Self::Absent
        }
    }

    fn vacation_loss(self, data: &DataPlan, rows: Option<&SettingsRows>) -> Option<Loss> {
        (self == Self::Present
            && data.vacation
            && !data.sieve
            && rows.is_none_or(|rows| rows.vacation.is_none()))
        .then(|| Loss {
            kind: LossKind::Setting,
            detail: SIEVE_VACATION.into(),
        })
    }
}

fn vacation_size_loss(vacation: &VacationResponse) -> Option<Loss> {
    let (oversized, outcome) = match vacation.target_fit() {
        TargetFit::Fits => return None,
        TargetFit::Trimmed(oversized) => (oversized, " not copied; the rest of the response is"),
        TargetFit::TextFromHtml(oversized, _) => (
            oversized,
            " not copied; a text body taken from the HTML body is",
        ),
        TargetFit::Dropped(oversized) => (
            oversized,
            ", and no body fits, so the vacation response is not copied and the target's is turned off",
        ),
    };
    let mut detail = String::from(VACATION_TOO_LARGE);
    let _ = write!(detail, ": {oversized}{outcome}");
    Some(Loss {
        kind: LossKind::Setting,
        detail: detail.into_boxed_str(),
    })
}

impl JobCtx {
    pub(super) fn record_losses(&self, id: AccountId, losses: Vec<Loss>) -> Result<(), Error> {
        if losses.is_empty() {
            return Ok(());
        }
        let at = OffsetDateTime::now_utc();
        self.state
            .write(move |tx| record_losses(tx, id, &losses, at))
            .map_err(Error::from)
    }

    fn target_caps(&self) -> Result<RuleCaps, Error> {
        let read = match self.target_connect() {
            Ok(connect) => XClient::connect(connect.url.as_str(), connect.auth, connect.options)
                .and_then(|client| client.user_redirects())
                .map_err(stalwart_error),
            Err(TargetConnectError::Secret(SecretError::Cancelled { .. })) => {
                return Err(Error::Cancelled);
            }
            Err(error) => Err(Error::Usage(error.to_string())),
        };
        caps_or_default(read, &self.logger())
    }
}

fn caps_or_default(read: Result<usize, Error>, logger: &Logger) -> Result<RuleCaps, Error> {
    match read {
        Ok(redirects) => Ok(RuleCaps { redirects }),
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Err(error) => {
            let caps = RuleCaps::default();
            logger.warn(format_args!(
                "settings: cannot read how many addresses the target forwards a message to, assuming {}: {error}",
                caps.redirects
            ));
            Ok(caps)
        }
    }
}

fn drop_over_cap(rules: &mut Vec<Keyed<MailRuleRow>>, caps: RuleCaps, losses: &mut Vec<Loss>) {
    rules.retain(|rule| {
        let count = rule.row.redirects();
        if count <= caps.redirects {
            return true;
        }
        let mut detail = String::with_capacity(rule.row.name.len() + 160);
        write_rule_loss(
            &mut detail,
            &rule.row.name,
            LossEffect::RuleDropped,
            &LossReason::TooManyRedirects {
                count,
                limit: caps.redirects,
            },
        );
        detail.push_str("; forwarding to");
        for address in rule.row.redirect_addresses() {
            let _ = write!(detail, " {address}");
        }
        losses.push(Loss {
            kind: LossKind::Rule,
            detail: detail.into(),
        });
        false
    });
}

fn redirect_loss(rules: Option<&[Keyed<MailRuleRow>]>, caps: RuleCaps) -> Option<Loss> {
    let redirects: usize = rules?.iter().map(|rule| rule.row.redirects()).sum();
    if redirects <= caps.redirects {
        return None;
    }
    let mut detail = String::with_capacity(160);
    let _ = write!(
        detail,
        "Stalwart forwards each message to at most {} {}; when several forwarding rules match one message, only the first forwards",
        caps.redirects,
        if caps.redirects == 1 {
            "address"
        } else {
            "addresses"
        }
    );
    Some(Loss {
        kind: LossKind::Rule,
        detail: detail.into(),
    })
}

struct ReadRules {
    rules: Option<Vec<Keyed<MailRuleRow>>>,
    opened: Option<Archive>,
}

impl DataPlan {
    fn read_rules(
        &self,
        rows: &mut SettingsRows,
        mail: &Summary,
        archive: &Path,
        mode: RunMode,
        losses: &mut Vec<Loss>,
    ) -> Result<ReadRules, Error> {
        losses.extend(self.off_part_losses(rows));
        losses.extend(self.unread_part_losses(
            rows.forwarding.as_deref(),
            rows.rules.is_none().then_some(RULES_UNREAD),
        ));
        let (rules, opened) = match self.readable_rules(rows, mail, losses) {
            Some(raw) => {
                let opened = Archive::open(archive)?;
                let converted = raw.convert(opened.store(), mode, RuleCaps::UNCAPPED)?;
                losses.extend(converted.losses.iter().map(rule_loss));
                (Some(converted.rules), Some(opened))
            }
            None => (None, None),
        };
        losses.extend(self.unread_part_losses(
            rules.as_deref(),
            rows.forwarding.is_none().then_some(FORWARDING_UNREAD),
        ));
        Ok(ReadRules { rules, opened })
    }

    fn readable_rules(
        &self,
        rows: &mut SettingsRows,
        mail: &Summary,
        losses: &mut Vec<Loss>,
    ) -> Option<RawRules> {
        let raw = rows.rules.take().filter(|_| self.rules)?;
        if mail
            .get(ObjectType::Mailbox)
            .is_none_or(|counts| counts.failed == 0)
        {
            return Some(raw);
        }
        match raw.len() {
            0 => {}
            held => losses.push(Loss::rule(format_args!(
                "the source's mail rules ({held}): not migrated this run, {FOLDER_FAILED}"
            ))),
        }
        if self.forwarding {
            losses.extend(held_rules(
                rows.forwarding.as_deref().unwrap_or_default(),
                FOLDER_FAILED,
            ));
        }
        None
    }

    fn off_part_losses<'a>(&self, rows: &'a SettingsRows) -> impl Iterator<Item = Loss> + 'a {
        let forwarding = rows
            .forwarding
            .as_deref()
            .filter(|_| !self.forwarding)
            .unwrap_or_default();
        let rules = rows
            .rules
            .as_ref()
            .filter(|raw| !self.rules && !raw.is_empty())
            .map(|_| Loss {
                kind: LossKind::Rule,
                detail: RULES_OFF.into(),
            });
        held_rules(forwarding, FORWARDING_OFF).chain(rules)
    }

    fn unread_part_losses<'a>(
        &self,
        held: Option<&'a [Keyed<MailRuleRow>]>,
        other_unread: Option<&'static str>,
    ) -> impl Iterator<Item = Loss> + 'a {
        let reason = other_unread.filter(|_| self.rules && self.forwarding);
        held.zip(reason)
            .into_iter()
            .flat_map(|(held, reason)| held_rules(held, reason))
    }
}

fn held_rules<'a>(
    held: &'a [Keyed<MailRuleRow>],
    reason: &'a str,
) -> impl Iterator<Item = Loss> + 'a {
    held.iter().map(move |rule| {
        let mut detail = String::with_capacity(rule.row.name.len() + reason.len() + 40);
        let _ = write!(
            detail,
            "mail rule \"{}\": not migrated this run, {reason}",
            rule.row.name
        );
        Loss {
            kind: LossKind::Rule,
            detail: detail.into(),
        }
    })
}

fn rule_loss(loss: &RuleLoss) -> Loss {
    let mut detail = String::with_capacity(loss.rule.len() + 96);
    write_rule_loss(&mut detail, &loss.rule, loss.effect, &loss.reason);
    Loss {
        kind: LossKind::Rule,
        detail: detail.into(),
    }
}

fn write_rule_loss(detail: &mut String, rule: &str, effect: LossEffect, reason: &LossReason) {
    let _ = write!(detail, "mail rule \"{rule}\": {effect}, {reason}");
}

impl DataPlan {
    pub(crate) fn settings_import(
        &self,
        rows: SettingsRows,
        rules: Option<Vec<Keyed<MailRuleRow>>>,
        account_id: &str,
    ) -> SettingsImport {
        let SettingsRows {
            url,
            identities,
            vacation,
            rules: _,
            forwarding,
            sieve,
        } = rows;
        let rules = if self.rules { rules } else { Some(Vec::new()) };
        let forwarding = if self.forwarding {
            forwarding
        } else {
            Some(Vec::new())
        };
        SettingsImport {
            url: url.into_string(),
            account_id: account_id.to_owned(),
            source_change: SourceChange::Reject,
            identities: identities.filter(|_| self.identities),
            vacation: vacation.filter(|_| self.vacation),
            rules: mail_rules(rules, forwarding),
            sieve: sieve.filter(|_| self.sieve),
        }
    }
}

fn mail_rules(
    rules: Option<Vec<Keyed<MailRuleRow>>>,
    forwarding: Option<Vec<Keyed<MailRuleRow>>>,
) -> Option<Vec<Keyed<MailRuleRow>>> {
    let (Some(rules), Some(mut list)) = (rules, forwarding) else {
        return None;
    };
    for (position, forward) in (0..).zip(list.iter_mut()) {
        forward.row.position = position;
    }
    let offset = i64::try_from(list.len()).unwrap_or(i64::MAX);
    list.reserve(rules.len());
    list.extend(rules.into_iter().map(|mut rule| {
        rule.row.position = rule.row.position.saturating_add(offset);
        rule
    }));
    Some(list)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/settings/tests.rs"]
mod tests;
