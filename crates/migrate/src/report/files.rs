/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::mem;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use age::secrecy::SecretString;
use age::{Encryptor, Recipient, scrypt};
use rusqlite::Connection;
use serde::Serialize;
use time::OffsetDateTime;
use zeroize::Zeroizing;

use crate::flow::api::{Actor, ApiError, ApiErrorKind, FileRef, Response, Secret};
use crate::flow::audit::AuditRecord;
use crate::flow::id::{DownloadKind, ReportFormat};
use crate::flow::msg::Msg;
use crate::flow::table::csv_field;
use crate::plan::Plan;
use crate::project::atomic::{Access, write_new};
use crate::project::{ProjectDir, ProjectError};
use crate::scheduler::Initiator;
use crate::secrets::VaultHandle;
use crate::secrets::password::{EXPORT_PASSPHRASE_MIN_CHARS, TempKey, TempPasswords};
use crate::state::StateHandle;
use crate::state::audit::{AuditAction, AuditEntry};

use super::{Report, Users};

const JSON: &str = "application/json";
const HTML: &str = "text/html; charset=utf-8";
const CSV: &str = "text/csv";
const LDIF: &str = "text/x-ldif";
const TOML: &str = "application/toml";
const AGE: &str = "application/octet-stream";
const JSONL: &str = "application/jsonl";
const AUDIT_PREFIX: &str = "audit-";
const JSONL_EXTENSION: &str = "jsonl";
const USERS_PREFIX: &str = "users-";
const TEMP_PREFIX: &str = "temp-passwords-";
const TEMP_EXTENSION: &str = "csv.age";
const TEMP_COLUMNS: [&str; 2] = ["address", "temporary_password"];
const SCRYPT_LOG_N: u8 = 18;
const AGE_HEADER_RESERVE: usize = 512;
const AGE_CHUNK: usize = 64 * 1024;
const AGE_TAG: usize = 16;
const ROW_RESERVE: usize = 512;
const MAX_NAME_TRIES: u32 = 10_000;
const BASE_DN_REQUIRED: &str = "the LDIF users export needs --base-dn";
const BASE_DN_LDIF_ONLY: &str = "--base-dn applies only to the LDIF users export";
const TEMP_USERS_ONLY: &str = "temporary passwords are included only in the users export";
const NO_TEMPORARY: &str = "no account has a temporary password, so the file lists none";
const PASSPHRASE_TEMP_ONLY: &str = "a passphrase applies only to the temporary passwords download";

pub(crate) struct Files<'a> {
    pub reader: &'a Connection,
    pub dir: &'a ProjectDir,
    pub plan: &'a Plan,
    pub secrets: Secrets<'a>,
}

#[derive(Clone, Copy)]
pub(crate) enum Secrets<'a> {
    Open(Held<'a>),
    Finished,
}

#[derive(Clone, Copy)]
pub(crate) struct Held<'a> {
    pub vault: &'a VaultHandle,
    pub state: &'a StateHandle,
    pub actor: &'a Actor,
}

#[derive(Clone, Copy)]
enum UsersFormat {
    Csv,
    Json,
    Ldif,
}

#[derive(Serialize)]
struct DownloadAudit<'a> {
    accounts: usize,
    file: &'a str,
}

struct Written {
    path: PathBuf,
    warnings: Vec<Box<str>>,
}

impl Files<'_> {
    pub(crate) fn report(&self, format: ReportFormat) -> Response {
        let media_type = match format {
            ReportFormat::Json => JSON,
            ReportFormat::Html => HTML,
        };
        self.write_report(format).map_or_else(
            |error| Response::project_error(&error),
            |path| Response::file(path, media_type, Vec::new()),
        )
    }

    pub(crate) fn download(
        &self,
        kind: DownloadKind,
        base_dn: Option<&str>,
        temp_passwords: bool,
        passphrase: Option<&Secret>,
    ) -> Response {
        if passphrase.is_some() && kind != DownloadKind::TemporaryPasswords {
            return Response::usage(&PASSPHRASE_TEMP_ONLY);
        }
        let format = match (kind, base_dn) {
            (DownloadKind::UsersLdif, None) => return Response::usage(&BASE_DN_REQUIRED),
            (DownloadKind::UsersLdif, Some(base_dn)) if base_dn.trim().is_empty() => {
                return Response::usage(&BASE_DN_REQUIRED);
            }
            (DownloadKind::UsersLdif, Some(_)) => UsersFormat::Ldif,
            (_, Some(_)) => return Response::usage(&BASE_DN_LDIF_ONLY),
            (DownloadKind::UsersCsv, None) => UsersFormat::Csv,
            (DownloadKind::UsersJson, None) => UsersFormat::Json,
            (_, None) if temp_passwords => return Response::usage(&TEMP_USERS_ONLY),
            (DownloadKind::Plan, None) => return Response::file(self.dir.plan(), TOML, Vec::new()),
            (DownloadKind::TemporaryPasswords, None) => {
                let Secrets::Open(held) = self.secrets else {
                    return finished_refusal();
                };
                let Some(passphrase) = passphrase.filter(|passphrase| {
                    passphrase.expose().chars().count() >= EXPORT_PASSPHRASE_MIN_CHARS
                }) else {
                    return Response::usage(&format_args!(
                        "the temporary passwords download needs a passphrase of at least \
                         {EXPORT_PASSPHRASE_MIN_CHARS} characters"
                    ));
                };
                return Response::written(self.write_temp_passwords(held, passphrase), AGE);
            }
            (DownloadKind::Audit, None) => {
                return self.write_audit().map_or_else(
                    |error| Response::project_error(&error),
                    |path| Response::file(path, JSONL, Vec::new()),
                );
            }
        };
        let held = match (temp_passwords, self.secrets) {
            (false, _) => None,
            (true, Secrets::Open(held)) => Some(held),
            (true, Secrets::Finished) => return finished_refusal(),
        };
        Response::written(
            self.write_users(kind, format, base_dn.unwrap_or_default(), held),
            format.media_type(),
        )
    }

    fn write_report(&self, format: ReportFormat) -> Result<PathBuf, ProjectError> {
        let report = Report::read(self.reader, self.plan, OffsetDateTime::now_utc())?;
        let out = match format {
            ReportFormat::Json => {
                let mut out = Vec::new();
                report.write_json(&mut out)?;
                out
            }
            ReportFormat::Html => {
                let mut out = String::new();
                let name = self.dir.root().file_name().unwrap_or_default();
                report.write_html(&name.to_string_lossy(), &mut out);
                out.into_bytes()
            }
        };
        let path = self.report_path("", format.name())?;
        write_new(&path, &out, Access::Private)?;
        Ok(path)
    }

    fn write_audit(&self) -> Result<PathBuf, ProjectError> {
        let mut out = Vec::new();
        let mut serialized = Ok(());
        AuditRecord::each_in(self.reader, |record| {
            serialized = serde_json::to_writer(&mut out, record);
            if serialized.is_ok() {
                out.push(b'\n');
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        })?;
        serialized.map_err(|_| ProjectError::StateMalformed { what: "audit" })?;
        let path = self.report_path(AUDIT_PREFIX, JSONL_EXTENSION)?;
        write_new(&path, &out, Access::Private)?;
        Ok(path)
    }

    fn write_users(
        &self,
        kind: DownloadKind,
        format: UsersFormat,
        base_dn: &str,
        held: Option<Held<'_>>,
    ) -> Result<Written, ProjectError> {
        let users = Users::read(self.reader, self.plan)?;
        let mut warnings = Vec::new();
        let passwords = match held {
            Some(held) => Some((held, stored_passwords(held, &users, &mut warnings)?)),
            None => None,
        };
        let stored: Option<&TempPasswords> =
            passwords.as_ref().map(|(_, (_, passwords))| passwords);
        let reserve = users.rows.len().saturating_mul(ROW_RESERVE);
        let out = match format {
            UsersFormat::Json => {
                let mut out = Zeroizing::new(Vec::with_capacity(reserve));
                users.write_json(stored, &mut out)?;
                out
            }
            UsersFormat::Csv => text_bytes(reserve, |text| users.write_csv(stored, text)),
            UsersFormat::Ldif => text_bytes(reserve, |text| {
                warnings.extend(users.write_ldif(base_dn, stored, text));
            }),
        };
        let path = self.report_path(USERS_PREFIX, format.extension())?;
        if let Some((held, (accounts, _))) = passwords {
            held.audit_download(kind, accounts, &path)?;
        }
        write_new(&path, &out, Access::Private)?;
        Ok(Written { path, warnings })
    }

    fn write_temp_passwords(
        &self,
        held: Held<'_>,
        passphrase: &Secret,
    ) -> Result<Written, ProjectError> {
        let users = Users::read(self.reader, self.plan)?;
        let mut warnings = Vec::new();
        let (accounts, passwords) = stored_passwords(held, &users, &mut warnings)?;
        if accounts == 0 {
            warnings.push(NO_TEMPORARY.into());
        }
        let mut csv = Zeroizing::new(String::with_capacity(
            accounts.saturating_add(1).saturating_mul(ROW_RESERVE),
        ));
        for (index, column) in TEMP_COLUMNS.iter().enumerate() {
            csv_field(&mut csv, index, column);
        }
        csv.push('\n');
        for row in users
            .rows
            .iter()
            .filter(|row| row.temporary_account().is_some())
        {
            csv_field(&mut csv, 0, &row.address);
            csv_field(
                &mut csv,
                1,
                row.temporary_password(&passwords).unwrap_or_default(),
            );
            csv.push('\n');
        }
        let sealed =
            seal(passphrase, csv.as_bytes()).map_err(ProjectError::io(&self.dir.reports()))?;
        let path = self.report_path(TEMP_PREFIX, TEMP_EXTENSION)?;
        held.audit_download(DownloadKind::TemporaryPasswords, accounts, &path)?;
        write_new(&path, &sealed, Access::Private)?;
        Ok(Written { path, warnings })
    }

    fn report_path(&self, prefix: &str, extension: &str) -> Result<PathBuf, ProjectError> {
        let reports = self.dir.reports();
        let now = OffsetDateTime::now_utc();
        let mut name = String::new();
        for attempt in 0..MAX_NAME_TRIES {
            name.clear();
            let _ = write!(
                name,
                "{prefix}{:04}{:02}{:02}T{:02}{:02}{:02}Z",
                now.year(),
                u8::from(now.month()),
                now.day(),
                now.hour(),
                now.minute(),
                now.second()
            );
            if attempt > 0 {
                let _ = write!(name, "-{attempt}");
            }
            let _ = write!(name, ".{extension}");
            let path = reports.join(&name);
            if !path.try_exists().map_err(ProjectError::io(&path))? {
                return Ok(path);
            }
        }
        Err(ProjectError::Exists {
            path: reports.join(name),
        })
    }
}

fn finished_refusal() -> Response {
    Response::from(ApiError::new(
        ApiErrorKind::Refused,
        Msg::ErrorFinishedTempPasswords,
        Box::default(),
    ))
}

fn stored_passwords(
    held: Held<'_>,
    users: &Users,
    warnings: &mut Vec<Box<str>>,
) -> Result<(usize, TempPasswords), ProjectError> {
    let keys: Vec<TempKey> = users.temporary().map(TempKey::new).collect();
    let wanted = keys.len();
    let passwords = held.vault.stored_temp_passwords(keys)?;
    let missing = wanted.saturating_sub(passwords.len());
    if missing > 0 {
        let (noun, verb) = if missing == 1 {
            ("account", "has")
        } else {
            ("accounts", "have")
        };
        warnings.push(
            format!(
                "{missing} {noun} {verb} no stored temporary password (it is never \
                 created again, for example after the secret store was wiped); \
                 reset it on the target"
            )
            .into_boxed_str(),
        );
    }
    Ok((wanted, passwords))
}

impl Held<'_> {
    fn audit_download(
        self,
        kind: DownloadKind,
        accounts: usize,
        path: &Path,
    ) -> Result<(), ProjectError> {
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let detail = serde_json::to_string(&DownloadAudit {
            accounts,
            file: &file,
        })
        .map_err(|_| ProjectError::StateMalformed {
            what: "audit.detail",
        })?;
        let actor = Initiator::Operator(self.actor.clone()).to_string();
        self.state.write(move |tx| {
            AuditEntry {
                at: OffsetDateTime::now_utc(),
                actor: &actor,
                action: AuditAction::TempPasswordDownload,
                object: kind.name(),
                detail: Some(&detail),
            }
            .append(tx)
        })
    }
}

impl UsersFormat {
    const fn extension(self) -> &'static str {
        match self {
            UsersFormat::Csv => "csv",
            UsersFormat::Json => "json",
            UsersFormat::Ldif => "ldif",
        }
    }

    const fn media_type(self) -> &'static str {
        match self {
            UsersFormat::Csv => CSV,
            UsersFormat::Json => JSON,
            UsersFormat::Ldif => LDIF,
        }
    }
}

fn text_bytes(reserve: usize, write: impl FnOnce(&mut String)) -> Zeroizing<Vec<u8>> {
    let mut text = Zeroizing::new(String::with_capacity(reserve));
    write(&mut text);
    Zeroizing::new(mem::take(&mut *text).into_bytes())
}

fn seal(passphrase: &Secret, plain: &[u8]) -> io::Result<Vec<u8>> {
    let mut recipient = scrypt::Recipient::new(SecretString::from(passphrase.expose()));
    recipient.set_work_factor(SCRYPT_LOG_N);
    let encryptor = Encryptor::with_recipients([&recipient as &dyn Recipient].into_iter())
        .map_err(io::Error::other)?;
    let tags = (plain.len() / AGE_CHUNK)
        .saturating_add(1)
        .saturating_mul(AGE_TAG);
    let mut writer = encryptor.wrap_output(Vec::with_capacity(
        plain
            .len()
            .saturating_add(tags)
            .saturating_add(AGE_HEADER_RESERVE),
    ))?;
    writer.write_all(plain)?;
    writer.finish()
}

impl Response {
    fn written(result: Result<Written, ProjectError>, media_type: &str) -> Response {
        match result {
            Ok(Written { path, warnings }) => Response::file(path, media_type, warnings),
            Err(error) => Response::project_error(&error),
        }
    }

    fn file(path: PathBuf, media_type: &str, warnings: Vec<Box<str>>) -> Response {
        Response::File(FileRef {
            path: path.into_boxed_path(),
            media_type: media_type.into(),
            warnings: warnings.into_boxed_slice(),
        })
    }
}
