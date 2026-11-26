/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ffi::OsStr;
use std::fmt::Write;
use std::fs;
use std::mem;
use std::path::{Component, Path as FsPath};
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::header::{ALLOW, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use vandelay_migrate::flow::api::{
    Actor, ApiError, ApiErrorKind, FileRef, Request, Response as ApiResponse, Secret,
};
use vandelay_migrate::flow::id::{DownloadKind, ReportFormat};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::project::ProjectDir;
use vandelay_migrate::text::ExactText;
use zeroize::Zeroizing;

use crate::app::App;
use crate::projects::Slot;
use crate::render::block::Place;
use crate::render::block::downloads::{self, LATEST_REPORT, Warned, form_method};
use crate::render::{Ctx, RenderCtx, confirm};
use crate::session::Authed;

use super::projects::{failed, not_found};
use super::tables::unexpected;
use super::wizard::{Reply, refreshed, refusal};
use super::{Aborted, blocking, plan};

const REPORT: &str = "report";
const USERS: &str = "users";
const ROOT: &str = "/";

struct Exported {
    media: Box<str>,
    extension: Box<str>,
    bytes: Vec<u8>,
    warnings: Box<[Box<str>]>,
}

struct Asked {
    place: Option<Place>,
    kind: DownloadKind,
    base_dn: Box<str>,
    sure: bool,
}

#[derive(Deserialize)]
pub struct FileQuery {
    #[serde(default)]
    base_dn: Option<String>,
    #[serde(default)]
    step: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    sure: String,
}

#[derive(Deserialize)]
pub struct PassphraseForm {
    #[serde(default)]
    step: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    passphrase: String,
    #[serde(default)]
    repeat: String,
    #[serde(default)]
    sure: String,
}

pub async fn latest(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let format = file
        .split_once('.')
        .filter(|(report, _)| *report == LATEST_REPORT)
        .and_then(|(_, extension)| ReportFormat::from_name(extension.as_bytes()));
    let (Some(format), Some(slot)) = (format, app.projects.get(&id)) else {
        return not_found(&app, &headers);
    };
    match exported(&slot, &authed, Request::Report { format }).await {
        Ok(Ok(file)) => attached(REPORT, file),
        Ok(Err(error)) => failed(&app, &authed, &headers, &error),
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn file(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, kind)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<FileQuery>,
) -> Response {
    let (Some(kind), Some(slot)) = (
        DownloadKind::from_name(kind.as_bytes()),
        app.projects.get(&id),
    ) else {
        return not_found(&app, &headers);
    };
    if kind == DownloadKind::Plan {
        return plan::download(State(app), Extension(authed), Path(id), headers).await;
    }
    let FileQuery {
        base_dn,
        step,
        account,
        sure,
    } = query;
    let asked = Asked {
        place: Place::parse(&step, account.as_deref()),
        kind,
        base_dn: base_dn.as_deref().unwrap_or_default().into(),
        sure: confirm::sure(&sure),
    };
    let request = Request::Download {
        kind,
        base_dn: base_dn.map(String::into_boxed_str),
        temp_passwords: false,
        passphrase: None,
    };
    match exported(&slot, &authed, request).await {
        Ok(Ok(file)) => answered(&app, &authed, &headers, &slot, file, &asked),
        Ok(Err(error)) => failed(&app, &authed, &headers, &error),
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn passwords(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, kind)): Path<(String, String)>,
    headers: HeaderMap,
    Form(form): Form<PassphraseForm>,
) -> Response {
    let PassphraseForm {
        step,
        account,
        passphrase,
        repeat,
        sure,
    } = form;
    let mut passphrase = Zeroizing::new(passphrase);
    let repeat = Zeroizing::new(repeat);
    let (Some(kind), Some(slot), Some(place)) = (
        DownloadKind::from_name(kind.as_bytes()),
        app.projects.get(&id),
        Place::parse(&step, account.as_deref()),
    ) else {
        return not_found(&app, &headers);
    };
    if kind != DownloadKind::TemporaryPasswords {
        return head().await;
    }
    if *passphrase != *repeat {
        let error = ApiError::new(
            ApiErrorKind::Usage,
            Msg::UiPassphraseMismatch,
            Box::default(),
        );
        return refused(&app, &authed, &headers, &slot, place, &error).await;
    }
    let asked = Asked {
        place: Some(place),
        kind,
        base_dn: Box::default(),
        sure: confirm::sure(&sure),
    };
    let request = Request::Download {
        kind,
        base_dn: None,
        temp_passwords: false,
        passphrase: Some(Secret::new(mem::take(&mut *passphrase))),
    };
    match exported(&slot, &authed, request).await {
        Ok(Ok(file)) => answered(&app, &authed, &headers, &slot, file, &asked),
        Ok(Err(error)) => refused(&app, &authed, &headers, &slot, place, &error).await,
        Err(aborted) => aborted.into_response(),
    }
}

async fn refused(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Arc<Slot>,
    place: Place,
    error: &ApiError,
) -> Response {
    let notes = vec![refusal(error, slot)];
    refreshed(app, authed, headers, slot, place, Reply::Page, notes).await
}

pub async fn head() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(ALLOW, Method::GET.as_str())],
    )
        .into_response()
}

const fn stem(kind: DownloadKind) -> &'static str {
    match kind {
        DownloadKind::UsersCsv | DownloadKind::UsersJson | DownloadKind::UsersLdif => USERS,
        DownloadKind::Plan | DownloadKind::TemporaryPasswords | DownloadKind::Audit => kind.name(),
    }
}

async fn exported(
    slot: &Arc<Slot>,
    authed: &Authed,
    request: Request,
) -> Result<Result<Exported, Box<ApiError>>, Aborted> {
    let worker = slot.clone();
    let actor = authed.actor();
    blocking(move || read(&worker, &actor, request)).await
}

fn answered(
    app: &App,
    authed: &Authed,
    headers: &HeaderMap,
    slot: &Slot,
    file: Exported,
    asked: &Asked,
) -> Response {
    if asked.sure || file.warnings.is_empty() || form_method(asked.kind).is_none() {
        return attached(stem(asked.kind), file);
    }
    let path = asked
        .place
        .map_or_else(|| ROOT.to_owned(), |place| place.path(&slot.id));
    let ctx = Ctx::authed(app, headers, &authed.csrf, &path);
    let rc = RenderCtx::new(&authed.csrf, &slot.id);
    let warned = Warned {
        place: asked.place,
        kind: asked.kind,
        base_dn: &asked.base_dn,
        warnings: &file.warnings,
    };
    downloads::warned(&ctx, &rc, &warned).into_response()
}

fn read(slot: &Slot, actor: &Actor, request: Request) -> Result<Exported, Box<ApiError>> {
    let FileRef {
        path,
        media_type,
        warnings,
    } = match slot.request(actor, request) {
        ApiResponse::File(file) => file,
        ApiResponse::Error(error) => return Err(without_path(error, &slot.dir)),
        _ => return Err(Box::new(unexpected())),
    };
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return Err(Box::new(unexpected()));
    };
    let Some((_, extension)) = name.split_once('.') else {
        return Err(Box::new(unexpected()));
    };
    let extension = extension.into();
    let path = ProjectDir::new(&slot.dir).reports().join(name);
    match fs::read(&path) {
        Ok(bytes) => Ok(Exported {
            media: media_type,
            extension,
            bytes,
            warnings,
        }),
        Err(error) => Err(Box::new(plan::engine_error(ExactText::boxed(&error)))),
    }
}

fn without_path(mut error: Box<ApiError>, project: &FsPath) -> Box<ApiError> {
    if error.msg == Msg::ErrorEngine
        && let [Arg::Text(text)] = &mut *error.args
        && let Some((shown, reason)) = text.rsplit_once(": ")
        && names_project(FsPath::new(shown), project)
    {
        *text = reason.into();
    }
    error
}

fn names_project(shown: &FsPath, project: &FsPath) -> bool {
    let reports = ProjectDir::new(project).reports();
    if shown.is_absolute()
        || reports
            .file_name()
            .is_some_and(|name| shown.components().any(|part| part.as_os_str() == name))
    {
        return true;
    }
    let mut shown = spelled(shown);
    let mut project = spelled(project).peekable();
    project.peek().is_some() && project.all(|part| shown.next() == Some(part))
}

fn spelled(path: &FsPath) -> impl Iterator<Item = Component<'_>> {
    path.components()
        .filter(|component| *component != Component::CurDir)
}

fn attached(stem: &str, file: Exported) -> Response {
    let mut disposition = String::with_capacity(48);
    let _ = write!(
        disposition,
        "attachment; filename=\"{stem}.{}\"",
        file.extension
    );
    let (Ok(media), Ok(disposition)) = (
        HeaderValue::from_str(&file.media),
        HeaderValue::from_str(&disposition),
    ) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        [(CONTENT_TYPE, media), (CONTENT_DISPOSITION, disposition)],
        file.bytes,
    )
        .into_response()
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/routes/downloads/tests.rs"]
mod tests;
