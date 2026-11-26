/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod actions;
pub mod checks;
pub mod control;
pub mod counts;
pub mod downloads;
pub mod fields;
pub mod guide;
pub mod notice;
pub mod overrides;
pub mod summary;
pub mod table;

use std::fmt::Write;

use maud::{Markup, html};
use vandelay_migrate::flow::api::{AccountRef, Request};
use vandelay_migrate::flow::id::{StepId, TableId};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::{Block, StepView};
use vandelay_migrate::jobs::AccountId;

use crate::guard::CSRF_FIELD;

use super::RenderCtx;

pub const STEP_FORM: &str = "step-form";
const STEP_FORM_FIELDS: &str = "[form=step-form]";
pub const STEP_BODY: &str = "step-body";
pub const STEP_TARGET: &str = "#step-body";
pub const DIALOG_SYNC: &str = "body:queue all";
pub const RELOAD_SYNC: &str = "body:queue first";
const STEP_SAVE: &str = "step-save";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Step(StepId),
    Account(AccountId),
}

impl Place {
    pub fn of(view: &StepView) -> Place {
        view.blocks
            .iter()
            .find_map(|block| match block {
                Block::Overrides { account, .. } => Some(Place::Account(*account)),
                _ => None,
            })
            .unwrap_or(Place::Step(view.step))
    }

    pub fn parse(step: &str, account: Option<&str>) -> Option<Place> {
        match StepId::from_name(step.as_bytes())? {
            StepId::AccountDetail => account.and_then(account_id).map(Place::Account),
            step => Some(Place::Step(step)),
        }
    }

    pub const fn step(self) -> StepId {
        match self {
            Place::Step(step) => step,
            Place::Account(_) => StepId::AccountDetail,
        }
    }

    pub const fn account(self) -> Option<AccountId> {
        match self {
            Place::Step(_) => None,
            Place::Account(account) => Some(account),
        }
    }

    pub fn request(self) -> Request {
        match self {
            Place::Step(step) => Request::Step { step },
            Place::Account(account) => Request::Account {
                id: AccountRef::Id(account),
            },
        }
    }

    pub fn path(self, project: &str) -> String {
        let mut path = String::with_capacity(project.len() + 34);
        let _ = match self {
            Place::Step(step) => write!(path, "/p/{project}/s/{}", step.name()),
            Place::Account(account) => write!(path, "/p/{project}/accounts/{account}"),
        };
        path
    }
}

pub fn account_id(value: &str) -> Option<AccountId> {
    value
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .map(AccountId::new)
}

#[derive(Debug, Clone, Copy)]
enum Cell<'a> {
    Block(&'a Block),
    Actions {
        before: &'a [Block],
        actions: &'a Block,
        after: &'a [Block],
    },
}

impl Cell<'_> {
    const fn narrow(&self) -> bool {
        matches!(
            self,
            Cell::Actions { .. } | Cell::Block(Block::Summary { .. } | Block::Downloads { .. })
        )
    }
}

const fn is_notice(block: &&Block) -> bool {
    matches!(block, Block::Notice { .. })
}

fn cells(mut rest: &[Block]) -> Vec<Cell<'_>> {
    let mut cells = Vec::with_capacity(rest.len());
    loop {
        let (notes, tail) = rest.split_at(rest.iter().take_while(is_notice).count());
        match tail.split_first() {
            Some((actions @ Block::Actions { .. }, tail)) => {
                let (after, next) = tail.split_at(tail.iter().take_while(is_notice).count());
                let (after, next) = match next.first() {
                    Some(Block::Actions { .. }) => (&[][..], tail),
                    _ => (after, next),
                };
                cells.push(Cell::Actions {
                    before: notes,
                    actions,
                    after,
                });
                rest = next;
            }
            Some((block, tail)) => {
                cells.extend(notes.iter().map(Cell::Block));
                cells.push(Cell::Block(block));
                rest = tail;
            }
            None => {
                cells.extend(notes.iter().map(Cell::Block));
                return cells;
            }
        }
    }
}

fn laid_out(place: Place) -> bool {
    match place {
        Place::Account(_) => true,
        Place::Step(step) => StepId::OPS.contains(&step),
    }
}

fn grid(rc: &RenderCtx<'_>, place: Place, blocks: &[Block]) -> Markup {
    let cells = cells(blocks);
    html! {
        div class="tile-grid ops" {
            @for run in cells.chunk_by(|a, b| a.narrow() && b.narrow()) {
                @let lone = run.len() % 2 == 1;
                @for (i, cell) in run.iter().enumerate() {
                    @let wide = !cell.narrow() || (lone && i + 1 == run.len());
                    div class=(if wide { "cell wide" } else { "cell" }) {
                        (cell_markup(rc, place, cell))
                    }
                }
            }
        }
    }
}

fn cell_markup(rc: &RenderCtx<'_>, place: Place, cell: &Cell<'_>) -> Markup {
    match cell {
        Cell::Block(block @ Block::Overrides { .. }) => html! {
            div class="tile" { (render(rc, place, block)) }
        },
        Cell::Block(block) => render(rc, place, block),
        Cell::Actions {
            before,
            actions,
            after,
        } => html! {
            div class="tile actions" {
                @for block in *before {
                    (render(rc, place, block))
                }
                (render(rc, place, actions))
                @for block in *after {
                    (render(rc, place, block))
                }
            }
        },
    }
}

pub fn blocks(
    rc: &RenderCtx<'_>,
    view: &StepView,
    detect: Option<Markup>,
    test: Option<Markup>,
) -> Markup {
    let place = Place::of(view);
    if gridded(view) {
        return html! {
            (grid(rc, place, &view.blocks))
            @if let Some(test) = &test {
                (test)
            }
        };
    }
    let last_fields = view
        .blocks
        .iter()
        .rposition(|block| matches!(block, Block::Fields { .. }));
    let detect_after = view.blocks.iter().position(|block| {
        matches!(
            block,
            Block::Fields {
                section: Msg::SectionSourceSystem,
                ..
            }
        )
    });
    let discovered = view.step == StepId::Accounts
        && view.blocks.iter().any(|block| {
            matches!(
                block,
                Block::Notice {
                    msg: Msg::DiscoveryDone,
                    ..
                }
            )
        });
    let probes = view
        .blocks
        .iter()
        .zip(view.blocks.iter().skip(1))
        .enumerate()
        .find_map(|(i, (block, next))| {
            checks::probe_log(block)
                .filter(|_| matches!(next, Block::Summary { .. }))
                .map(|rows| (i, rows))
        });
    html! {
        @if detect_after.is_none() {
            @if let Some(detect) = &detect {
                (detect)
            }
        }
        @for (i, block) in view.blocks.iter().enumerate() {
            @if !matches!(block, Block::Guide { .. }) && probes.is_none_or(|(at, _)| at != i) {
                (render(rc, place, block))
            }
            @if let Some((_, rows)) = probes.filter(|&(at, _)| at + 1 == i) {
                (checks::render_probe_log(rc, rows))
            }
            @if detect_after == Some(i) {
                @if let Some(detect) = &detect {
                    (detect)
                }
            }
            @if last_fields == Some(i) {
                (step_form(rc, view))
                @if let Some(test) = &test {
                    (test)
                }
            }
        }
        @if last_fields.is_none() {
            @if let Some(test) = &test {
                (test)
            }
        }
        @if discovered {
            (table::render(rc, StepId::Accounts, TableId::Accounts))
        }
    }
}

pub fn guides(rc: &RenderCtx<'_>, view: &StepView) -> Markup {
    html! {
        @if !gridded(view) {
            @for block in &view.blocks {
                @if let Block::Guide { guide } = block {
                    (guide::render(rc, *guide))
                }
            }
        }
    }
}

fn gridded(view: &StepView) -> bool {
    laid_out(Place::of(view)) && step_form_fields(view).is_none()
}

pub fn step_form_fields(view: &StepView) -> Option<&'static str> {
    view.blocks
        .iter()
        .any(|block| matches!(block, Block::Fields { .. }))
        .then_some(STEP_FORM_FIELDS)
}

fn step_form(rc: &RenderCtx<'_>, view: &StepView) -> Markup {
    let action = rc.url(format_args!("s/{}", view.step.name()));
    html! {
        form id=(STEP_FORM) class="form-actions" method="post" action=(action) novalidate
            hx-post=(action) hx-target={ "#" (STEP_BODY) } hx-swap="outerHTML" {
            (csrf(rc))
            button id=(STEP_SAVE) class="pill primary" type="submit" { (rc.text(Msg::UiSave)) }
        }
    }
}

pub fn render(rc: &RenderCtx<'_>, place: Place, block: &Block) -> Markup {
    match block {
        Block::Fields {
            section,
            advanced,
            fields,
        } => fields::render(rc, *section, *advanced, fields),
        Block::Overrides { account, rows } => overrides::render(rc, *account, rows),
        Block::Table { table, .. } => table::render(rc, place.step(), *table),
        Block::Checks { rows } => checks::render(rc, rows),
        Block::Summary { rows } => summary::render(rc, rows),
        Block::TypeCounts { rows } => counts::render(rc, rows),
        Block::Notice { level, msg, args } => notice::render(rc, *level, *msg, args),
        Block::Actions { actions } => actions::render(rc, place, actions),
        Block::Guide { guide } => guide::render(rc, *guide),
        Block::Downloads { items } => downloads::render(rc, place, items),
    }
}

pub fn csrf(rc: &RenderCtx<'_>) -> Markup {
    html! {
        input type="hidden" name=(CSRF_FIELD) value=(rc.csrf);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/web/src/render/block/tests.rs"]
mod tests;
