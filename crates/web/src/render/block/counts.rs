/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use maud::{Markup, html};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::TypeCountRow;

use super::summary::datum;
use crate::render::RenderCtx;
use crate::render::icon::Icon;

pub fn render(rc: &RenderCtx<'_>, rows: &[TypeCountRow]) -> Markup {
    html! {
        section class="tile type-counts" aria-label=(rc.text(Msg::UiTypeCounts)) {
            div class="table-scroll" tabindex="0" {
                table class="data-table" {
                    caption { span class="caption-line" { (Icon::Table) (rc.text(Msg::UiTypeCounts)) } }
                    thead {
                        tr {
                            @for column in TypeCountRow::COLUMNS {
                                th scope="col" { (rc.text(column)) }
                            }
                        }
                    }
                    tbody {
                        @if rows.is_empty() {
                            tr { td class="empty" colspan=(TypeCountRow::COLUMNS.len()) { (rc.text(Msg::UiNothingCopied)) } }
                        }
                        @for row in rows {
                            tr data-type=(row.ty.token()) {
                                th scope="row" { (row.ty.0.label()) }
                                @for count in row.counts() {
                                    td { (datum(rc, &count)) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
