/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::slice;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Margin;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use vandelay_migrate::flow::api::ActionOn;
use vandelay_migrate::flow::id::{ActionId, StepId, TableId};
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::table::SelectBy;
use vandelay_migrate::flow::value::FieldEdit;
use vandelay_migrate::flow::view::ChoiceView;

use crate::keymap::{code, key, keys, resolve};
use crate::screens::step::Then;
use crate::text::{self, LOCALE};
use crate::theme::{Level, Theme};
use crate::widgets::chrome::{centered, clear_popup, wrap_lines};

use super::WIDTH;

const CHROME_ROWS: u16 = 4;
const GUTTER: u16 = 4;
const PROMPT: &str = "y yes    n no";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkAction {
    Confirm,
    Cancel,
}

keys! { pub BULK_KEYS, pub BULK_HINTS: BulkAction;
    "y" Confirm "yes" "yes" [key('y')],
    "n esc enter" Cancel "no" "no" [key('n'), code(KeyCode::Esc), code(KeyCode::Enter)],
}

pub enum Ask {
    Select {
        table: TableId,
        by: SelectBy,
        count: u64,
    },
    Skip(ActionOn),
    AutoSwitch {
        action: ActionId,
        on: ActionOn,
        choice: ChoiceView,
    },
    Untick {
        step: StepId,
        edits: Vec<FieldEdit>,
        then: Then,
        selected: u64,
        staying: Option<u64>,
    },
}

pub struct Bulk {
    ask: Ask,
    address: Option<Arg>,
}

impl Bulk {
    pub fn new(
        table: TableId,
        by: SelectBy,
        total: Option<u64>,
        address: Option<&str>,
    ) -> Result<Bulk, SelectBy> {
        let count = match &by {
            SelectBy::All | SelectBy::None | SelectBy::Filter { .. } => total.unwrap_or(0),
            SelectBy::Ids {
                ids,
                selected: false,
            } => u64::try_from(ids.len()).unwrap_or(u64::MAX),
            SelectBy::Ids { selected: true, .. } | SelectBy::Csv(_) => return Err(by),
        };
        Ok(Bulk {
            ask: Ask::Select { table, by, count },
            address: address.map(|address| Arg::Text(address.into())),
        })
    }

    pub fn skip(on: ActionOn, address: Option<&str>) -> Bulk {
        Bulk {
            ask: Ask::Skip(on),
            address: address.map(|address| Arg::Text(address.into())),
        }
    }

    pub fn auto_switch(action: ActionId, on: ActionOn, choice: ChoiceView) -> Bulk {
        Bulk {
            ask: Ask::AutoSwitch { action, on, choice },
            address: None,
        }
    }

    pub fn untick(
        step: StepId,
        edits: Vec<FieldEdit>,
        then: Then,
        selected: u64,
        staying: Option<u64>,
    ) -> Bulk {
        Bulk {
            ask: Ask::Untick {
                step,
                edits,
                then,
                selected,
                staying,
            },
            address: None,
        }
    }

    pub fn handle(&self, event: KeyEvent) -> Option<BulkAction> {
        resolve(BULK_KEYS, event)
    }

    pub fn confirmed(self) -> Ask {
        self.ask
    }

    pub fn question(&self, out: &mut String) {
        let taken = match &self.ask {
            Ask::Select { by, count, .. } => {
                let shown = Arg::Count(*count);
                match by {
                    SelectBy::All => {
                        return Msg::UiConfirmSelectAll.append(LOCALE, &[shown], out);
                    }
                    SelectBy::None => {
                        return Msg::UiConfirmSkipAll.append(LOCALE, &[shown], out);
                    }
                    SelectBy::Filter { filter, selected } => {
                        let msg = if *selected {
                            Msg::UiConfirmSelectMatching
                        } else {
                            Msg::UiConfirmSkipMatching
                        };
                        return msg.append(LOCALE, &[shown, Arg::Text(filter.clone())], out);
                    }
                    SelectBy::Ids { .. } | SelectBy::Csv(_) => *count,
                }
            }
            Ask::Skip(_) => 1,
            Ask::AutoSwitch { .. } => return Msg::ConfirmAutoSwitch.append(LOCALE, &[], out),
            Ask::Untick { selected: 1, .. } => {
                return Msg::UiConfirmUntickAllOne.append(LOCALE, &[], out);
            }
            Ask::Untick { selected, .. } => {
                return Msg::UiConfirmUntickAll.append(LOCALE, &[Arg::Count(*selected)], out);
            }
        };
        match &self.address {
            Some(address) => Msg::UiConfirmUntick.append(LOCALE, slice::from_ref(address), out),
            None => {
                let mut count = String::new();
                text::accounts(&mut count, taken);
                Msg::UiConfirmUntick.append(LOCALE, &[Arg::Text(count.into())], out);
            }
        }
    }

    pub fn render(&self, frame: &mut Frame, theme: &Theme) {
        let mut question = String::new();
        self.question(&mut question);
        let width = WIDTH.min(frame.area().width).saturating_sub(GUTTER).max(1);
        let mut lines: Vec<Line> = wrap_lines(&question, usize::from(width))
            .map(|row| Line::styled(row, theme.text()))
            .collect();
        let mut staying = String::new();
        if let Ask::Untick {
            staying: Some(count),
            ..
        } = &self.ask
        {
            Msg::UiConfirmUntickStaying.append(LOCALE, &[Arg::Count(*count)], &mut staying);
            lines.push(Line::default());
            lines.extend(
                wrap_lines(&staying, usize::from(width)).map(|row| Line::styled(row, theme.text())),
            );
        }
        let height = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .saturating_add(CHROME_ROWS);
        let popup = centered(frame.area(), WIDTH, height);
        clear_popup(frame, popup, theme);
        let mut title = String::from(" ");
        title.push_str(match &self.ask {
            Ask::Select { table, .. } => table.title().text(LOCALE),
            Ask::Skip(_) => ActionId::Skip.label().text(LOCALE),
            Ask::AutoSwitch { action, .. } => action.label().text(LOCALE),
            Ask::Untick { .. } => Msg::FieldSelectionAll.text(LOCALE),
        });
        title.push(' ');
        let block = theme.popup_block(title, theme.level(Level::Warn));
        let inner = block.inner(popup).inner(Margin::new(1, 0));
        frame.render_widget(block, popup);
        lines.push(Line::default());
        lines.push(Line::styled(PROMPT, theme.strong()));
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/dialog/bulk/tests.rs"]
mod tests;
