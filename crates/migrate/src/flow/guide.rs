/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use vandelay_connect::SystemId;
use vandelay_connect::csv::{self, Column};
use vandelay_connect::dovecot::{
    MASTER_ACL_SETTINGS_2_3, MASTER_ACL_SETTINGS_2_4, MASTER_USER_SETTINGS_2_3,
    MASTER_USER_SETTINGS_2_4, PASSWD_FILE, POSTFIX_DIR,
};
use vandelay_connect::google::{DWD_SCOPES, IMAP_ROUTE_SCOPES, OPTIONAL_DWD_SCOPES};
use vandelay_connect::microsoft::REQUIRED_PERMISSIONS;

use super::fields::{FieldId, StepDraft};
use super::id::GuideId;
use super::msg::Locale;
use crate::plan::CutoverMode;

const OPEN: &str = "{{";
const CLOSE: &str = "}}";
const FIELD: &str = "field:";
const USERS_EXPORT_COLUMNS: &[&str] = &[
    "address",
    "display_name",
    "kind",
    "aliases",
    "groups",
    "members",
    "quota",
    "password",
    "switched_at",
    "temporary_password",
];

impl GuideId {
    pub const fn source(self) -> &'static str {
        match self {
            GuideId::StalwartSource => include_str!("../../guides/stalwart-source.markdown"),
            GuideId::DovecotMaster => include_str!("../../guides/dovecot-master.markdown"),
            GuideId::DockerMailserver => include_str!("../../guides/docker-mailserver.markdown"),
            GuideId::Iredmail => include_str!("../../guides/iredmail.markdown"),
            GuideId::Mailcow => include_str!("../../guides/mailcow.markdown"),
            GuideId::Modoboa => include_str!("../../guides/modoboa.markdown"),
            GuideId::Mailu => include_str!("../../guides/mailu.markdown"),
            GuideId::MailInABox => include_str!("../../guides/mail-in-a-box.markdown"),
            GuideId::Zimbra => include_str!("../../guides/zimbra.markdown"),
            GuideId::Exchange => include_str!("../../guides/exchange.markdown"),
            GuideId::Imap => include_str!("../../guides/imap.markdown"),
            GuideId::Csv => include_str!("../../guides/csv.markdown"),
            GuideId::SplitDelivery => include_str!("../../guides/split-delivery.markdown"),
            GuideId::Proxy => include_str!("../../guides/proxy.markdown"),
            GuideId::MailMerge => include_str!("../../guides/mail-merge.markdown"),
            GuideId::Microsoft365 => include_str!("../../guides/m365.markdown"),
            GuideId::Google => include_str!("../../guides/google.markdown"),
        }
    }

    pub fn write_markdown(self, locale: Locale, out: &mut String) {
        expand_into(self.source(), locale, out);
    }
}

fn expand_into(source: &str, locale: Locale, out: &mut String) {
    let mut rest = source;
    while let Some((head, tail)) = rest.split_once(OPEN) {
        out.push_str(head);
        let Some((name, after)) = tail.split_once(CLOSE) else {
            out.push_str(OPEN);
            rest = tail;
            continue;
        };
        if !expand(name, locale, out) {
            out.push_str(OPEN);
            out.push_str(name);
            out.push_str(CLOSE);
        }
        rest = after;
    }
    out.push_str(rest);
}

fn expand(name: &str, locale: Locale, out: &mut String) -> bool {
    if let Some(key) = name.strip_prefix(FIELD) {
        let Some(field) = FieldId::from_key(key.as_bytes()) else {
            return false;
        };
        let spec = field.spec();
        let _ = write!(
            out,
            "**{}** (`{}`, `--{}`)",
            spec.label.text(locale),
            spec.key,
            spec.flag
        );
        return true;
    }
    hashify::fnc_map!(name.as_bytes(),
        "dovecot.master.2.3" => fenced(MASTER_USER_SETTINGS_2_3, out),
        "dovecot.master.2.4" => fenced(MASTER_USER_SETTINGS_2_4, out),
        "dovecot.acl.2.3" => fenced(MASTER_ACL_SETTINGS_2_3, out),
        "dovecot.acl.2.4" => fenced(MASTER_ACL_SETTINGS_2_4, out),
        "dovecot.passwd_file" => code(PASSWD_FILE, out),
        "dovecot.postfix_dir" => code(POSTFIX_DIR, out),
        "csv.columns" => code_list(Column::ALL.iter().map(|column| column.name()), out),
        "users.columns" => code_list(USERS_EXPORT_COLUMNS.iter().copied(), out),
        "m365.permissions" => code_list(REQUIRED_PERMISSIONS.iter().copied(), out),
        "google.scopes" => code_list(DWD_SCOPES.iter().copied(), out),
        "google.optional_scopes" => code_list(OPTIONAL_DWD_SCOPES.iter().copied(), out),
        "google.imap_scopes" => code_list(IMAP_ROUTE_SCOPES.iter().copied(), out),
        "csv.max_rows" => {
            let _ = write!(out, "{}", csv::MAX_ROWS);
        },
        "csv.max_aliases" => {
            let _ = write!(out, "{}", csv::MAX_ALIASES);
        },
        _ => return false
    );
    true
}

fn code(text: &str, out: &mut String) {
    out.push('`');
    out.push_str(text);
    out.push('`');
}

fn fenced(block: &str, out: &mut String) {
    out.push_str("```\n");
    out.push_str(block);
    out.push_str("```");
}

fn code_list<'a>(names: impl Iterator<Item = &'a str>, out: &mut String) {
    for (i, name) in names.enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        code(name, out);
    }
}

impl StepDraft {
    pub fn guides_beside(&self, chosen: Option<&StepDraft>) -> impl Iterator<Item = GuideId> {
        let chosen = match (self, chosen) {
            (StepDraft::SourceDetect(_), Some(access)) => access.guides(),
            _ => &[],
        };
        chosen.iter().chain(self.guides()).copied()
    }

    pub fn guides(&self) -> &'static [GuideId] {
        match self {
            StepDraft::SourceDetect(draft) if draft.has_proxy() => &[GuideId::Proxy],
            StepDraft::SourceAccess(draft) => match draft.system {
                Some(SystemId::Dovecot) => &[GuideId::DovecotMaster],
                Some(SystemId::DockerMailserver) => &[GuideId::DockerMailserver],
                Some(SystemId::IRedMail) => &[GuideId::Iredmail],
                Some(SystemId::Mailcow) => &[GuideId::Mailcow],
                Some(SystemId::Modoboa) => &[GuideId::Modoboa],
                Some(SystemId::Mailu) => &[GuideId::Mailu],
                Some(SystemId::MailInABox) => &[GuideId::MailInABox],
                Some(SystemId::Zimbra) => &[GuideId::Zimbra],
                Some(SystemId::ExchangeOnPrem) => &[GuideId::Exchange, GuideId::Csv],
                Some(SystemId::Imap) => &[GuideId::Imap, GuideId::Csv],
                Some(SystemId::Microsoft365) => &[GuideId::Microsoft365],
                Some(SystemId::Google) => &[GuideId::Google],
                _ => &[],
            },
            StepDraft::Cutover(draft) => match draft.mode.unwrap_or_default() {
                CutoverMode::Proxy => &[GuideId::Proxy, GuideId::SplitDelivery, GuideId::MailMerge],
                CutoverMode::Domain => &[GuideId::MailMerge],
                CutoverMode::None => &[],
            },
            _ => &[],
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/guide/tests.rs"]
mod tests;
