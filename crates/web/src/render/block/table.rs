/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use maud::{Markup, html};
use vandelay_migrate::flow::id::{StepId, TableId};
use vandelay_migrate::flow::msg::{Arg, Msg};

use crate::render::RenderCtx;
use crate::render::icon::Icon;
use crate::render::table::{self, Host, Listing, OUTER_AT_ONCE};

pub fn render(rc: &RenderCtx<'_>, step: StepId, table: TableId) -> Markup {
    let name = table.name();
    let listing = Listing::new(table, Some(step), Host::Step);
    let selectable = listing.selectable();
    let columns = table.columns();
    let span = columns.len() + usize::from(selectable);
    let mut opened = listing.clone();
    opened.host = Host::Page;
    let id = listing.tile_id();
    html! {
        section class="tile table-tile" id=(id) data-table=(name) {
            div class="table-scroll" {
                table class="data-table" id={ "t-" (name) } {
                    caption { span class="caption-line" { (Icon::Table) (rc.text(table.title())) } }
                    thead {
                        tr {
                            @if selectable {
                                th scope="col" class="select" {
                                    span class="visually-hidden" { (rc.msg(Msg::UiSelectRow, &[Arg::Msg(table.title())])) }
                                }
                            }
                            @for column in columns {
                                th scope="col" data-column=(column.name) { (rc.text(column.label)) }
                            }
                        }
                    }
                    tbody id={ "t-" (name) "-rows" } {
                        tr {
                            td colspan=(span) {
                                a href=(opened.href(rc.project)) { (rc.text(table.title())) }
                            }
                        }
                    }
                }
            }
            div hidden hx-get=(listing.href(rc.project)) hx-trigger="load" hx-target={ "#" (id) } hx-swap=(OUTER_AT_ONCE) {}
            (listing.state())
        }
        (table::resync(rc, &listing))
    }
}
