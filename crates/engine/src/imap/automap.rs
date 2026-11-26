/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::archive::LocalId;
use crate::archive::rows::{MailboxRole, Mailboxes, RoleOrigin, Write};
use crate::logging::Logger;

type Role = &'static str;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Automap {
    Enabled,
    Disabled,
}

pub struct SpecialUse;

impl SpecialUse {
    pub fn role(attributes: &[String]) -> Option<&'static str> {
        SpecialUse::roles(attributes).next()
    }

    pub fn roles(attributes: &[String]) -> impl Iterator<Item = Role> {
        attributes.iter().filter_map(|attr| {
            hashify::map_ignore_case!(attr.as_bytes(), Role,
                "\\all" => "all",
                "\\archive" => "archive",
                "\\drafts" => "drafts",
                "\\flagged" => "flagged",
                "\\important" => "important",
                "\\junk" => "junk",
                "\\sent" => "sent",
                "\\trash" => "trash",
            )
            .copied()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderRole {
    Source(Role),
    Name(Role),
    Canonical(Role),
}

impl FolderRole {
    pub fn role(self) -> Role {
        match self {
            FolderRole::Source(role) | FolderRole::Name(role) | FolderRole::Canonical(role) => role,
        }
    }

    pub fn name_role(self) -> Option<Role> {
        match self {
            FolderRole::Source(_) => None,
            FolderRole::Name(role) | FolderRole::Canonical(role) => Some(role),
        }
    }

    pub fn settle<T>(
        items: &mut [T],
        claimed: &[Role],
        mut slot: impl FnMut(&mut T) -> &mut Option<FolderRole>,
    ) -> Vec<Role> {
        let mut candidates: Vec<NameCandidates> = Vec::new();
        for item in items.iter_mut() {
            let role = slot(item);
            let Some(name) = role.and_then(FolderRole::name_role) else {
                continue;
            };
            if claimed.contains(&name) {
                *role = None;
                continue;
            }
            let canonical = u32::from(matches!(role, Some(FolderRole::Canonical(_))));
            match candidates.iter_mut().find(|c| c.role == name) {
                Some(entry) => {
                    entry.total += 1;
                    entry.canonical += canonical;
                }
                None => candidates.push(NameCandidates {
                    role: name,
                    total: 1,
                    canonical,
                }),
            }
        }
        candidates.retain(|c| c.total > 1);
        if candidates.is_empty() {
            return Vec::new();
        }
        for item in items.iter_mut() {
            let role = slot(item);
            if let Some(name) = role.and_then(FolderRole::name_role)
                && let Some(entry) = candidates.iter().find(|c| c.role == name)
                && !(matches!(role, Some(FolderRole::Canonical(_))) && entry.canonical == 1)
            {
                *role = None;
            }
        }
        candidates
            .into_iter()
            .filter(|c| c.canonical != 1)
            .map(|c| c.role)
            .collect()
    }

    pub fn existing_row(
        current: Option<FolderRole>,
        mailboxes: &Mailboxes<'_>,
        id: LocalId,
        claimed: &[Role],
    ) -> rusqlite::Result<(Option<MailboxRole<'static>>, Write)> {
        let held = mailboxes.facts(id)?.and_then(|facts| facts.role);
        let role = FolderRole::rerun_role(current, held.as_deref(), claimed);
        let released = if held.is_some() && role.map(|r| r.name) != held.as_deref() {
            mailboxes.clear_role(id)?
        } else {
            Write::Unchanged
        };
        Ok((role, released))
    }

    pub fn released_role(
        current: Option<FolderRole>,
        mailboxes: &Mailboxes<'_>,
        id: LocalId,
        claimed: &[Role],
    ) -> rusqlite::Result<Option<String>> {
        let held = mailboxes.facts(id)?.and_then(|facts| facts.role);
        let role = FolderRole::rerun_role(current, held.as_deref(), claimed);
        Ok(held.filter(|held| role.map(|r| r.name) != Some(held.as_str())))
    }

    fn rerun_role(
        current: Option<FolderRole>,
        held: Option<&str>,
        claimed: &[Role],
    ) -> Option<MailboxRole<'static>> {
        if let Some(FolderRole::Source(role)) = current {
            return Some(MailboxRole::source(role));
        }
        let held = held?;
        if let Some(role) = current.filter(|c| c.role() == held) {
            return Some(role.into());
        }
        hashify::map!(held.as_bytes(), Role,
            "sent" => "sent",
            "drafts" => "drafts",
            "archive" => "archive",
        )
        .copied()
        .filter(|role| !claimed.contains(role))
        .map(|name| MailboxRole {
            name,
            origin: RoleOrigin::Held,
        })
    }

    pub fn warn_ambiguous(logger: &Logger, roles: &[Role]) {
        for role in roles {
            logger.warn(format_args!(
                "several folders are named like the {role} folder; none of them is given that role"
            ));
        }
    }
}

struct NameCandidates {
    role: Role,
    total: u32,
    canonical: u32,
}

impl From<FolderRole> for MailboxRole<'static> {
    fn from(role: FolderRole) -> Self {
        match role {
            FolderRole::Source(name) => MailboxRole {
                name,
                origin: RoleOrigin::Source,
            },
            FolderRole::Name(name) | FolderRole::Canonical(name) => MailboxRole {
                name,
                origin: RoleOrigin::Name,
            },
        }
    }
}

macro_rules! folder_names {
    ($($role:literal: [$($name:literal),* $(,)?]),* $(,)?) => {
        pub const FOLDER_NAMES: &[(&str, Role)] = &[$($(($name, $role),)*)*];

        impl Automap {
            pub fn role_from_name(name: &str) -> Option<Role> {
                hashify::map_ignore_case!(name.as_bytes(), Role, $($($name => $role,)*)*)
                    .copied()
            }
        }
    };
}

folder_names!(
    "sent": [
        "Sent", "Sent Mail", "Sent Items", "Sent Messages", "Sent-Mail", "[Gmail]/Sent Mail",
        "[Gmail]/Sent", "Gesendet", "Gesendete Elemente", "Envoyés", "Éléments envoyés",
        "Enviados", "Elementos enviados", "Posta inviata", "Enviadas", "Enviado",
        "Itens Enviados", "E-mails enviados", "Verzonden", "Verzonden items", "Wysłane",
        "Elementy wysłane", "Skickat", "Sendt", "Sendt post", "Sendte elementer", "Lähetetyt",
        "Odeslaná pošta", "Отправленные", "送信済みトレイ", "送信済みアイテム", "送信済み",
        "已发送邮件", "已发送消息", "寄件備份",
    ],
    "drafts": [
        "Drafts", "Draft", "[Gmail]/Drafts", "Entwürfe", "Brouillons", "Borradores", "Bozze",
        "Rascunhos", "Concepten", "Szkice", "Wersje robocze", "Kopie robocze", "Utkast",
        "Kladder", "Luonnokset", "Koncepty", "Черновики", "下書き", "草稿",
    ],
    "trash": [
        "Trash", "Deleted", "Deleted Items", "Deleted Messages", "[Gmail]/Trash", "[Gmail]/Bin",
        "Papierkorb", "Gelöschte Elemente", "Corbeille", "Éléments supprimés", "Papelera",
        "Elementos eliminados", "Cestino", "Posta eliminata", "Itens Eliminados", "Lixeira",
        "Itens Excluídos", "Prullenbak", "Verwijderde items", "Kosz", "Elementy usunięte",
        "Papperskorgen", "Borttaget", "Papirkurv", "Slettet post", "Slettede elementer",
        "Søppel", "Roskakori", "Poistetut", "Koš", "Odstraněná pošta", "Удалённые", "Удаленные",
        "Удаленные элементы", "Корзина", "ごみ箱", "ゴミ箱", "削除済みアイテム", "已删除邮件",
        "废件箱", "刪除的郵件", "垃圾桶",
    ],
    "junk": [
        "Junk", "Spam", "Junk E-mail", "Junk Email", "[Gmail]/Spam", "Junk-E-Mail",
        "Courrier indésirable", "Indésirables", "Correo no deseado", "Mensaje no deseado",
        "Correo basura", "Posta indesiderata", "Lixo eletrónico", "Lixo Eletrônico",
        "Ongewenste e-mail", "Ongewenst", "Wiadomości-śmieci", "Niechciane", "Skräppost",
        "Uønsket mail", "Søppelpost", "Nettsøppel", "Roskaposti", "Nevyžádaná pošta",
        "Nevyžádaná", "Нежелательная почта", "Спам", "迷惑メール", "垃圾邮件", "垃圾信",
        "垃圾郵件",
    ],
    "archive": [
        "Archive", "Archives", "Archived", "Archiv", "Archivio",
        "Archivi", "Arquivada", "Arquivamento", "Archief", "Archieven", "Archiwum",
        "Arkiv", "Arkisto", "Архив", "Архивы", "アーカイブ", "存档", "归档", "封存", "備存",
    ],
    "all": [
        "[Gmail]/All Mail", "[Gmail]/Alle Nachrichten", "[Gmail]/Tous les messages",
        "[Gmail]/Todos", "[Gmail]/Tutti i messaggi", "[Gmail]/Todo o correio",
        "[Gmail]/Wszystkie", "[Gmail]/Všechny zprávy",
    ],
);

impl Automap {
    pub fn role(
        self,
        folder_name: &str,
        attributes: &[String],
        namespace_prefix: &str,
    ) -> Option<&'static str> {
        self.classify(folder_name, attributes, namespace_prefix)
            .map(FolderRole::role)
    }

    pub fn classify(
        self,
        folder_name: &str,
        attributes: &[String],
        namespace_prefix: &str,
    ) -> Option<FolderRole> {
        if folder_name.eq_ignore_ascii_case("INBOX") {
            return Some(FolderRole::Source("inbox"));
        }
        if let Some(role) = SpecialUse::role(attributes) {
            return Some(FolderRole::Source(role));
        }
        if self == Automap::Disabled {
            return None;
        }
        let stripped = folder_name
            .get(..namespace_prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(namespace_prefix))
            .and_then(|_| folder_name.get(namespace_prefix.len()..))
            .unwrap_or(folder_name);
        let role = Automap::role_from_name(stripped)?;
        Some(
            if hashify::set_ignore_case!(
                stripped.as_bytes(),
                "Sent",
                "Drafts",
                "Trash",
                "Junk",
                "Archive",
            ) {
                FolderRole::Canonical(role)
            } else {
                FolderRole::Name(role)
            },
        )
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/imap/automap/tests.rs"]
mod tests;
