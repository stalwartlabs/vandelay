/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use vandelay_connect::google::Route;
use vandelay_connect::iredmail::Engine;

use crate::flow::msg::Msg;
use crate::flow::value::ChoiceSpec;

const LOCAL: &str = "local";
const SSH: &str = "ssh";
const POSTFIX_OFF: &str = "false";

pub const SYSTEMS: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: "dovecot",
        label: Msg::SystemDovecot,
    },
    ChoiceSpec {
        name: "docker-mailserver",
        label: Msg::SystemDockerMailserver,
    },
    ChoiceSpec {
        name: "iredmail",
        label: Msg::SystemIredmail,
    },
    ChoiceSpec {
        name: "imap",
        label: Msg::SystemImap,
    },
    ChoiceSpec {
        name: "m365",
        label: Msg::SystemMicrosoft365,
    },
    ChoiceSpec {
        name: "google",
        label: Msg::SystemGoogle,
    },
    ChoiceSpec {
        name: "mailcow",
        label: Msg::SystemMailcow,
    },
    ChoiceSpec {
        name: "modoboa",
        label: Msg::SystemModoboa,
    },
    ChoiceSpec {
        name: "mailu",
        label: Msg::SystemMailu,
    },
    ChoiceSpec {
        name: "mail-in-a-box",
        label: Msg::SystemMailInABox,
    },
    ChoiceSpec {
        name: "zimbra",
        label: Msg::SystemZimbra,
    },
    ChoiceSpec {
        name: "exchange",
        label: Msg::SystemExchange,
    },
];

pub const CLEARTEXT: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: "forbid",
        label: Msg::CleartextForbid,
    },
    ChoiceSpec {
        name: "allow",
        label: Msg::CleartextAllow,
    },
];

pub const HOST_KINDS: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: LOCAL,
        label: Msg::HostLocal,
    },
    ChoiceSpec {
        name: SSH,
        label: Msg::HostSsh,
    },
];

pub const SQL_ENGINES: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: Engine::Mysql.name(),
        label: Msg::SqlEngineMysql,
    },
    ChoiceSpec {
        name: Engine::Postgres.name(),
        label: Msg::SqlEnginePostgres,
    },
];

pub const GOOGLE_ROUTES: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: Route::Api.name(),
        label: Msg::RouteGmailApi,
    },
    ChoiceSpec {
        name: Route::Imap.name(),
        label: Msg::RouteImap,
    },
];

pub const USERDB_DRIVERS: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: "passwd-file",
        label: Msg::UserdbPasswdFile,
    },
    ChoiceSpec {
        name: "csv",
        label: Msg::UserdbCsv,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKind {
    Local,
    Ssh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostKindError;

impl FromStr for HostKind {
    type Err = HostKindError;

    fn from_str(s: &str) -> Result<HostKind, HostKindError> {
        hashify::map!(s.as_bytes(), HostKind, "local" => HostKind::Local, "ssh" => HostKind::Ssh)
            .copied()
            .ok_or(HostKindError)
    }
}

impl fmt::Display for HostKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HostKind::Local => LOCAL,
            HostKind::Ssh => SSH,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostfixDir {
    Dir(PathBuf),
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostfixDirError;

impl PostfixDir {
    pub(super) fn from_plan(postfix: Option<&PathBuf>) -> PostfixDir {
        postfix.map_or(PostfixDir::Off, |dir| PostfixDir::Dir(dir.clone()))
    }

    pub(super) fn into_plan(self) -> Option<PathBuf> {
        match self {
            PostfixDir::Dir(dir) => Some(dir),
            PostfixDir::Off => None,
        }
    }
}

impl FromStr for PostfixDir {
    type Err = PostfixDirError;

    fn from_str(s: &str) -> Result<PostfixDir, PostfixDirError> {
        if s.is_empty() {
            Err(PostfixDirError)
        } else if s == POSTFIX_OFF {
            Ok(PostfixDir::Off)
        } else {
            Ok(PostfixDir::Dir(PathBuf::from(s)))
        }
    }
}

impl fmt::Display for PostfixDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PostfixDir::Dir(dir) => dir.display().fmt(f),
            PostfixDir::Off => f.write_str(POSTFIX_OFF),
        }
    }
}
