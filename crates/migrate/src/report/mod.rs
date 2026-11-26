/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod document;
pub(crate) mod files;
mod html;
mod password;
mod users;

use std::collections::HashMap;

use rusqlite::{Connection, Row};
use serde::de::DeserializeOwned;
use time::OffsetDateTime;

use crate::project::ProjectError;
use crate::state::audit::AuditAction;

pub use self::document::{
    AccountReport, ConflictRow, FailedTask, LossRow, REPORT_FORMAT, Report, Times, VerifyRecord,
};
pub use self::password::PasswordKind;
pub use self::users::{USERS_COLUMNS, UserKind, UserRow, Users};

const PASSWORD_ROWS: &str = "SELECT object, detail FROM audit WHERE action = 'provision' \
     AND (detail LIKE 'created%' OR detail LIKE 'adopted%') ORDER BY id";
const TEMPORARY_ISSUED: &str = "SELECT EXISTS (SELECT 1 FROM audit WHERE action = ?1 \
     AND (detail LIKE ?2 OR detail LIKE ?3))";

pub fn temporary_issued(conn: &Connection) -> Result<bool, ProjectError> {
    let [created, adopted] = PasswordKind::Temporary.audit_patterns();
    Ok(conn
        .prepare_cached(TEMPORARY_ISSUED)?
        .query_row((AuditAction::Provision.as_str(), created, adopted), |row| {
            row.get(0)
        })?)
}

fn malformed(what: &'static str) -> ProjectError {
    ProjectError::StateMalformed { what }
}

fn time(seconds: Option<i64>, what: &'static str) -> Result<Option<OffsetDateTime>, ProjectError> {
    seconds
        .map(|seconds| OffsetDateTime::from_unix_timestamp(seconds).map_err(|_| malformed(what)))
        .transpose()
}

fn at(row: &Row<'_>, column: usize, what: &'static str) -> Result<OffsetDateTime, ProjectError> {
    OffsetDateTime::from_unix_timestamp(row.get(column)?).map_err(|_| malformed(what))
}

fn text<'r>(row: &'r Row<'_>, column: usize, what: &'static str) -> Result<&'r str, ProjectError> {
    row.get_ref(column)?.as_str().map_err(|_| malformed(what))
}

fn json<T: DeserializeOwned>(
    row: &Row<'_>,
    column: usize,
    what: &'static str,
) -> Result<T, ProjectError> {
    serde_json::from_str(text(row, column, what)?).map_err(|_| malformed(what))
}

fn password_kinds(conn: &Connection) -> Result<HashMap<Box<str>, PasswordKind>, ProjectError> {
    let mut kinds = HashMap::new();
    let mut select = conn.prepare_cached(PASSWORD_ROWS)?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let object = text(row, 0, "audit.object")?;
        let Some((kind, key)) = object.split_once(' ') else {
            continue;
        };
        if !matches!(
            UserKind::from_name(kind.as_bytes()),
            Some(UserKind::User | UserKind::Group | UserKind::Resource)
        ) {
            continue;
        }
        let detail = row
            .get_ref(1)?
            .as_str_or_null()
            .map_err(|_| malformed("audit.detail"))?;
        if let Some(password) = detail.and_then(PasswordKind::from_audit) {
            kinds.insert(key.to_lowercase().into_boxed_str(), password);
        }
    }
    Ok(kinds)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/report/tests.rs"]
mod tests;
