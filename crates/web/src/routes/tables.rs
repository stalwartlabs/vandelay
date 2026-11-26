/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::{Extension, Form};
use vandelay_migrate::flow::api::{
    Actor, ApiError, ApiErrorKind, Request, Response as ApiResponse,
};
use vandelay_migrate::flow::id::TableId;
use vandelay_migrate::flow::msg::{Arg, Args, Msg};
use vandelay_migrate::flow::table::{Page, PageRef, SelectBy, TableQuery};
use vandelay_migrate::flow::view::{Issue, Level};
use vandelay_migrate::jobs::AccountId;
use vandelay_migrate::text::ExactText;

use crate::app::App;
use crate::projects::Slot;
use crate::render::block::summary::Count;
use crate::render::confirm::{self, Ask, Confirm};
use crate::render::table::{
    self, Host, Listing, Loaded, PICK, PICK_CLEAR, PICK_MATCHING, ROW_FIELD, WAS_FIELD,
};
use crate::render::{Ctx, RenderCtx};
use crate::session::Authed;

use super::actions::account_address;
use super::projects::{not_found, status_of};
use super::wizard::{Reply, note, refusal};
use super::{blocking, see_other};

pub const HX_RETARGET: &str = "hx-retarget";
pub const HX_RESWAP: &str = "hx-reswap";
const HX_TRIGGER: &str = "hx-trigger";
const DIALOG_TARGET: &str = "body";
const DIALOG_SWAP: &str = "beforeend";
const SELECTED_FILTER: &str = "is:selected";

#[derive(Clone, Copy)]
pub(super) struct Here<'a> {
    pub app: &'a App,
    pub authed: &'a Authed,
    pub headers: &'a HeaderMap,
    pub reply: Reply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    Rows,
    Matching,
    Clear,
    Csv,
}

#[derive(Debug)]
struct Picked {
    pick: Pick,
    checked: Vec<u64>,
    was: Vec<u64>,
    csv: String,
    sure: bool,
}

impl Picked {
    fn parse(listing: &mut Listing, pairs: Vec<(String, String)>) -> Picked {
        let mut picked = Picked {
            pick: Pick::Rows,
            checked: Vec::new(),
            was: Vec::new(),
            csv: String::new(),
            sure: false,
        };
        for (key, value) in pairs {
            if listing.set(&key, &value) {
                continue;
            }
            hashify::fnc_map!(key.as_bytes(),
                "id" => {
                    picked.checked.extend(value.parse::<u64>().ok());
                },
                "was" => {
                    picked.was.extend(value.parse::<u64>().ok());
                },
                "pick" => {
                    picked.pick = hashify::map!(value.as_bytes(), Pick,
                        "matching" => Pick::Matching,
                        "clear" => Pick::Clear,
                        "csv" => Pick::Csv,
                    )
                    .copied()
                    .unwrap_or(Pick::Rows);
                },
                "csv" => {
                    picked.csv = value;
                },
                "sure" => {
                    picked.sure = confirm::sure(&value);
                },
                _ => {}
            );
        }
        picked.checked.sort_unstable();
        picked.checked.dedup();
        picked.was.sort_unstable();
        picked.was.dedup();
        picked
    }

    fn dropped(&self) -> impl Iterator<Item = u64> {
        self.was
            .iter()
            .copied()
            .filter(|id| self.checked.binary_search(id).is_err())
    }

    fn added(&self) -> impl Iterator<Item = u64> {
        self.checked
            .iter()
            .copied()
            .filter(|id| self.was.binary_search(id).is_err())
    }

    fn requests(self, listing: &Listing) -> Vec<SelectBy> {
        let filter = || listing.filter.clone();
        match self.pick {
            Pick::Rows => {
                let dropped: Box<[u64]> = self.dropped().collect();
                let added: Box<[u64]> = self.added().collect();
                [(dropped, false), (added, true)]
                    .into_iter()
                    .filter(|(ids, _)| !ids.is_empty())
                    .map(|(ids, selected)| SelectBy::Ids { ids, selected })
                    .collect()
            }
            Pick::Matching | Pick::Clear => {
                let selected = self.pick == Pick::Matching;
                let by = match (listing.filter.is_empty(), selected) {
                    (true, true) => SelectBy::All,
                    (true, false) => SelectBy::None,
                    (false, selected) => SelectBy::Filter {
                        filter: filter(),
                        selected,
                    },
                };
                vec![by]
            }
            Pick::Csv if self.csv.trim().is_empty() => Vec::new(),
            Pick::Csv => vec![SelectBy::Csv(self.csv.into_boxed_str())],
        }
    }
}

pub async fn table(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, table)): Path<(String, String)>,
    headers: HeaderMap,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    let (Some(table), Some(slot)) = (TableId::from_name(table.as_bytes()), app.projects.get(&id))
    else {
        return not_found(&app, &headers);
    };
    let reply = Reply::of(&headers);
    let mut listing = Listing::new(table, None, Host::Page);
    for (key, value) in &pairs {
        listing.set(key, value);
    }
    if reply == Reply::Page {
        listing.host = Host::Page;
    }
    let here = Here {
        app: &app,
        authed: &authed,
        headers: &headers,
        reply,
    };
    if listing.drop_long_filter() {
        return shown(here, &slot, &listing, Err(long_filter()), Vec::new());
    }
    let worker = slot.clone();
    let actor = authed.actor();
    let wanted = listing.clone();
    match blocking(move || load(&worker, &actor, &wanted)).await {
        Ok(loaded) => shown(here, &slot, &listing, loaded, Vec::new()),
        Err(aborted) => aborted.into_response(),
    }
}

pub async fn select(
    State(app): State<Arc<App>>,
    Extension(authed): Extension<Authed>,
    Path((id, table)): Path<(String, String)>,
    headers: HeaderMap,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let (Some(table), Some(slot)) = (
        TableId::from_name(table.as_bytes()).filter(|table| *table == TableId::Accounts),
        app.projects.get(&id),
    ) else {
        return not_found(&app, &headers);
    };
    let reply = Reply::of(&headers);
    let mut listing = Listing::new(table, None, Host::Page);
    let picked = Picked::parse(&mut listing, pairs);
    if reply == Reply::Page {
        listing.host = Host::Page;
    }
    let here = Here {
        app: &app,
        authed: &authed,
        headers: &headers,
        reply,
    };
    if listing.drop_long_filter() {
        return shown(here, &slot, &listing, Err(long_filter()), Vec::new());
    }
    if !picked.sure {
        match picked.pick {
            Pick::Matching | Pick::Clear => {
                return ask_sure(here, &slot, &listing, picked.pick).await;
            }
            Pick::Rows if picked.dropped().next().is_some() => {
                return ask_untick(here, &slot, &listing, &picked).await;
            }
            Pick::Rows | Pick::Csv => {}
        }
    }
    let requests = picked.requests(&listing);
    let worker = slot.clone();
    let actor = authed.actor();
    let wanted = listing.clone();
    let done = blocking(move || {
        let notes = {
            let _writing = worker.writing();
            selected(&worker, &actor, table, requests)
        };
        let loaded = match (reply, notes.is_empty()) {
            (Reply::Page, true) => None,
            _ => Some(load(&worker, &actor, &wanted)),
        };
        (notes, loaded)
    })
    .await;
    match done {
        Ok((_, None)) => see_other(&listing.href(&slot.id)),
        Ok((notes, Some(loaded))) => shown(here, &slot, &listing, loaded, notes),
        Err(aborted) => aborted.into_response(),
    }
}

fn selected(slot: &Slot, actor: &Actor, table: TableId, requests: Vec<SelectBy>) -> Vec<Issue> {
    let mut notes = Vec::new();
    let mut saved = false;
    for by in requests {
        let refused = match slot.request(actor, Request::Select { table, by }) {
            ApiResponse::Accepted { .. } => {
                saved = true;
                continue;
            }
            ApiResponse::Done { warnings } => {
                saved = true;
                notes.extend(warnings.into_vec().into_iter().map(|text| {
                    note(
                        Level::Warn,
                        Msg::IssueApplyWarning,
                        Box::new([Arg::Text(text)]),
                    )
                }));
                continue;
            }
            ApiResponse::Error(error) => refusal(&error, slot),
            _ => refusal(&unexpected(), slot),
        };
        notes.push(refused);
        if saved {
            notes.push(note(Level::Warn, Msg::UiSelectionPartly, Box::default()));
        }
        break;
    }
    notes
}

async fn ask_sure(here: Here<'_>, slot: &Arc<Slot>, listing: &Listing, pick: Pick) -> Response {
    let worker = slot.clone();
    let actor = here.authed.actor();
    let table = listing.table;
    let filter = (!listing.filter.is_empty()).then(|| listing.filter.clone());
    let counted = blocking(move || count(&worker, &actor, table, filter)).await;
    let total = match counted {
        Ok(Ok(total)) => total,
        Ok(Err(error)) => {
            return shown(here, slot, listing, Err(error), Vec::new());
        }
        Err(aborted) => return aborted.into_response(),
    };
    let shown_total = Arg::display(&Count(total));
    let filtered = !listing.filter.is_empty();
    let msg = match (pick, filtered) {
        (Pick::Matching, false) => Msg::UiConfirmSelectAll,
        (Pick::Matching, true) => Msg::UiConfirmSelectMatching,
        (_, false) => Msg::UiConfirmSkipAll,
        (_, true) => Msg::UiConfirmSkipMatching,
    };
    let args: Args = match filtered {
        true => Box::new([shown_total, Arg::Text(listing.filter.clone())]),
        false => Box::new([shown_total]),
    };
    let mut fields = listing.fields();
    fields.push((
        PICK,
        match pick {
            Pick::Matching => PICK_MATCHING,
            Pick::Clear | Pick::Rows | Pick::Csv => PICK_CLEAR,
        }
        .to_owned(),
    ));
    ask_yes(here, slot, listing, msg, &args, &fields)
}

async fn ask_untick(
    here: Here<'_>,
    slot: &Arc<Slot>,
    listing: &Listing,
    picked: &Picked,
) -> Response {
    let mut fields = listing.fields();
    fields.extend(picked.dropped().map(|id| (WAS_FIELD, id.to_string())));
    fields.extend(picked.added().map(|id| (ROW_FIELD, id.to_string())));
    let mut dropped = picked.dropped();
    let who: Box<str> = match (dropped.next(), dropped.next()) {
        (Some(id), None) => {
            let worker = slot.clone();
            let actor = here.authed.actor();
            let looked_up = blocking(move || {
                i64::try_from(id)
                    .ok()
                    .and_then(|id| account_address(&worker, &actor, AccountId::new(id)))
                    .unwrap_or_else(|| ExactText::boxed(&id))
            });
            match looked_up.await {
                Ok(who) => who,
                Err(aborted) => return aborted.into_response(),
            }
        }
        _ => {
            let count = Arg::display(&Count(picked.dropped().count() as u64));
            RenderCtx::new(&here.authed.csrf, &slot.id)
                .msg(Msg::UiAccountsCount, &[count])
                .into()
        }
    };
    ask_yes(
        here,
        slot,
        listing,
        Msg::UiConfirmUntick,
        &[Arg::Text(who)],
        &fields,
    )
}

fn ask_yes(
    here: Here<'_>,
    slot: &Slot,
    listing: &Listing,
    msg: Msg,
    args: &[Arg],
    fields: &[(&'static str, String)],
) -> Response {
    let rc = RenderCtx::new(&here.authed.csrf, &slot.id);
    let url = rc.url(format_args!("t/{}/selection", listing.table.name()));
    let target = listing.target();
    let back = listing.href(&slot.id);
    let title = rc.msg(msg, args);
    let asked = Confirm {
        url: &url,
        target: &target,
        title: &title,
        ask: Ask::Yes,
        about: &[],
        fields,
        back: &back,
    };
    confirming(here, &rc, &back, &asked)
}

pub(super) fn confirming(
    here: Here<'_>,
    rc: &RenderCtx<'_>,
    path: &str,
    asked: &Confirm<'_>,
) -> Response {
    match here.reply {
        Reply::Fragment => (
            [(HX_RETARGET, DIALOG_TARGET), (HX_RESWAP, DIALOG_SWAP)],
            Html(confirm::dialog(rc, asked).into_string()),
        )
            .into_response(),
        Reply::Page => {
            let ctx = Ctx::authed(here.app, here.headers, &here.authed.csrf, path);
            confirm::page(&ctx, rc, asked).into_response()
        }
    }
}

fn load(slot: &Slot, actor: &Actor, listing: &Listing) -> Result<Loaded, Box<ApiError>> {
    let table = listing.table;
    let page = query(slot, actor, table, listing.query())?;
    let selected = match listing.selectable() {
        true => count(slot, actor, table, Some(SELECTED_FILTER.into()))?,
        false => 0,
    };
    Ok(Loaded { page, selected })
}

pub(super) fn query(
    slot: &Slot,
    actor: &Actor,
    table: TableId,
    wanted: TableQuery,
) -> Result<Page, Box<ApiError>> {
    match slot.request(
        actor,
        Request::Query {
            table,
            query: wanted,
        },
    ) {
        ApiResponse::Page(page) => Ok(*page),
        ApiResponse::Error(error) => Err(error),
        _ => Err(Box::new(unexpected())),
    }
}

pub(super) fn selected_count(slot: &Slot, actor: &Actor, table: TableId) -> Option<u64> {
    count(slot, actor, table, Some(SELECTED_FILTER.into())).ok()
}

fn count(
    slot: &Slot,
    actor: &Actor,
    table: TableId,
    filter: Option<Box<str>>,
) -> Result<u64, Box<ApiError>> {
    let counted = TableQuery {
        filter,
        sort: None,
        page: Some(PageRef { offset: 0, size: 1 }),
    };
    query(slot, actor, table, counted).map(|page| page.total)
}

fn long_filter() -> Box<ApiError> {
    Box::new(ApiError::new(
        ApiErrorKind::Usage,
        Msg::FieldInvalid,
        Box::new([Arg::Msg(Msg::UiFilter)]),
    ))
}

pub(super) fn unexpected() -> ApiError {
    ApiError::new(ApiErrorKind::Usage, Msg::UiRequestRefused, Box::default())
}

fn shown(
    here: Here<'_>,
    slot: &Slot,
    listing: &Listing,
    loaded: Result<Loaded, Box<ApiError>>,
    mut notes: Vec<Issue>,
) -> Response {
    let (loaded, status) = match loaded {
        Ok(loaded) => (Some(loaded), StatusCode::OK),
        Err(error) => {
            notes.push(refusal(&error, slot));
            (None, status_of(error.kind))
        }
    };
    let status = match notes.iter().any(|found| found.level == Level::Error) {
        true if status == StatusCode::OK => StatusCode::UNPROCESSABLE_ENTITY,
        _ => status,
    };
    let rc = RenderCtx::new(&here.authed.csrf, &slot.id);
    match here.reply {
        Reply::Fragment => {
            let loaded = loaded.as_ref();
            let markup = match here.headers.contains_key(HX_TRIGGER) {
                true => table::swap(&rc, listing, loaded, &notes),
                false => table::tile(&rc, listing, loaded, &notes),
            };
            Html(markup.into_string()).into_response()
        }
        Reply::Page => {
            let path = listing.href(&slot.id);
            let ctx = Ctx::authed(here.app, here.headers, &here.authed.csrf, &path);
            let followed;
            let ctx = match slot.hold().runs() {
                true => {
                    followed = ctx.following(&slot.id);
                    &followed
                }
                false => &ctx,
            };
            (
                status,
                table::page(ctx, &rc, listing, loaded.as_ref(), &notes),
            )
                .into_response()
        }
    }
}
