/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Margin;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};
use vandelay_migrate::flow::api::{ActionChoice, ActionOn, FinishStep, FinishSteps, Request};
use vandelay_migrate::flow::id::ActionId;
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::view::ChoiceView;
use vandelay_migrate::jobs::VerifyDepth;

use crate::keymap::{Direction, code, key, keys, resolve};
use crate::text::LOCALE;
use crate::theme::{Level, Theme};
use crate::widgets::chrome::{centered, clear_popup};

use super::WIDTH;

const CHROME_ROWS: u16 = 6;
const CHECKED: &str = "[x] ";
const UNCHECKED: &str = "[ ] ";
pub(crate) const PICKED: &str = "(*) ";
pub(crate) const UNPICKED: &str = "( ) ";
const NOT_DELIVERED: &str = "confirm that the temporary passwords were delivered first";
const NO_STEP: &str = "choose at least one finish step";
const PICK_KEYS: &str = "up and down choose    enter run    esc cancel";
const CHECK_KEYS: &str = "space check    enter run    esc cancel";
const STEPS_KEYS: &str = "up and down move    space check    enter run    esc cancel";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceAction {
    Up,
    Down,
    Toggle,
    Submit,
    Cancel,
}

keys! { pub CHOICE_KEYS, pub CHOICE_HINTS: ChoiceAction;
    "up k" Up "previous" "previous" [code(KeyCode::Up), key('k')],
    "down j" Down "next" "next" [code(KeyCode::Down), key('j')],
    "space" Toggle "check a box" - [key(' ')],
    "enter" Submit "run the action" "run" [code(KeyCode::Enter)],
    "esc" Cancel "cancel" "cancel" [code(KeyCode::Esc)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Depth(VerifyDepth),
    Delivered {
        required: bool,
        checked: bool,
    },
    Finish {
        eligible: FinishSteps,
        chosen: FinishSteps,
        at: FinishStep,
    },
}

pub enum Chosen {
    Send(Request),
    Cancel,
    Consumed,
    Ignored,
}

pub struct Choice {
    action: ActionId,
    on: ActionOn,
    pick: Pick,
    error: Option<&'static str>,
}

impl Choice {
    pub fn new(action: ActionId, on: ActionOn, view: ChoiceView) -> Result<Choice, ActionOn> {
        let pick = match view {
            ChoiceView::None => return Err(on),
            ChoiceView::Depth { default } => Pick::Depth(default),
            ChoiceView::PasswordsDelivered { required } => Pick::Delivered {
                required,
                checked: false,
            },
            ChoiceView::Finish { default, eligible } => match eligible.iter().next() {
                Some(at) => Pick::Finish {
                    eligible,
                    chosen: default.intersect(eligible),
                    at,
                },
                None => return Err(on),
            },
        };
        Ok(Choice {
            action,
            on,
            pick,
            error: None,
        })
    }

    pub fn finish_steps(&self) -> Option<FinishSteps> {
        match self.pick {
            Pick::Finish { chosen, .. } => Some(chosen),
            Pick::Depth(_) | Pick::Delivered { .. } => None,
        }
    }

    pub fn depth(&self) -> Option<VerifyDepth> {
        match self.pick {
            Pick::Depth(depth) => Some(depth),
            Pick::Finish { .. } | Pick::Delivered { .. } => None,
        }
    }

    pub fn handle(&mut self, event: KeyEvent) -> Chosen {
        let Some(action) = resolve(CHOICE_KEYS, event) else {
            return Chosen::Ignored;
        };
        self.error = None;
        match action {
            ChoiceAction::Up => self.step(Direction::Back),
            ChoiceAction::Down => self.step(Direction::Forward),
            ChoiceAction::Toggle => self.toggle(),
            ChoiceAction::Submit => return self.submit(),
            ChoiceAction::Cancel => return Chosen::Cancel,
        }
        Chosen::Consumed
    }

    fn step(&mut self, by: Direction) {
        match &mut self.pick {
            Pick::Depth(depth) => {
                let all = VerifyDepth::ALL;
                let at = all.iter().position(|item| *item == *depth).unwrap_or(0);
                let next = match by {
                    Direction::Forward => at.saturating_add(1).min(all.len().saturating_sub(1)),
                    Direction::Back => at.saturating_sub(1),
                };
                if let Some(next) = all.get(next) {
                    *depth = *next;
                }
            }
            Pick::Delivered { .. } => {}
            Pick::Finish { eligible, at, .. } => {
                let current = *at;
                let next = match by {
                    Direction::Forward => {
                        eligible.iter().skip_while(|step| *step != current).nth(1)
                    }
                    Direction::Back => eligible.iter().take_while(|step| *step != current).last(),
                };
                *at = next.unwrap_or(current);
            }
        }
    }

    fn toggle(&mut self) {
        match &mut self.pick {
            Pick::Delivered { checked, .. } => *checked = !*checked,
            Pick::Finish { chosen, at, .. } => {
                let current = *at;
                *chosen = if chosen.contains(current) {
                    chosen.iter().filter(|step| *step != current).collect()
                } else {
                    chosen.with(current)
                };
            }
            Pick::Depth(_) => {}
        }
    }

    fn submit(&mut self) -> Chosen {
        let choice = match self.pick {
            Pick::Depth(depth) => ActionChoice::Depth(depth),
            Pick::Delivered {
                required: true,
                checked: false,
            } => {
                self.error = Some(NOT_DELIVERED);
                return Chosen::Consumed;
            }
            Pick::Delivered { checked: true, .. } => ActionChoice::PasswordsDelivered,
            Pick::Delivered { checked: false, .. } => ActionChoice::None,
            Pick::Finish { chosen, .. } if chosen.is_empty() => {
                self.error = Some(NO_STEP);
                return Chosen::Consumed;
            }
            Pick::Finish { chosen, .. } => ActionChoice::Finish { steps: chosen },
        };
        Chosen::Send(Request::Action {
            action: self.action,
            on: self.on.clone(),
            choice,
            confirm: None,
        })
    }

    fn rows(&self) -> u16 {
        let rows = match self.pick {
            Pick::Depth(_) => VerifyDepth::ALL.len(),
            Pick::Delivered { .. } => 1,
            Pick::Finish { eligible, .. } => eligible.iter().count(),
        };
        u16::try_from(rows).unwrap_or(u16::MAX)
    }

    fn keys(&self) -> &'static str {
        match self.pick {
            Pick::Depth(_) => PICK_KEYS,
            Pick::Delivered { .. } => CHECK_KEYS,
            Pick::Finish { .. } => STEPS_KEYS,
        }
    }

    pub fn render(&self, frame: &mut Frame, theme: &Theme) {
        let height = self.rows().saturating_add(CHROME_ROWS);
        let popup = centered(frame.area(), WIDTH, height);
        clear_popup(frame, popup, theme);
        let mut title = String::from(" ");
        title.push_str(self.action.label().text(LOCALE));
        title.push(' ');
        let block = theme.popup_block(title, theme.accent);
        let inner = block.inner(popup).inner(Margin::new(1, 0));
        frame.render_widget(block, popup);
        let mut lines = Vec::with_capacity(usize::from(height));
        lines.push(Line::default());
        let mut row = |mark: &str, label: Msg, at: bool| {
            let mut text = String::from(mark);
            text.push_str(label.text(LOCALE));
            let style = if at { theme.selected } else { theme.text() };
            lines.push(Line::styled(text, style));
        };
        match self.pick {
            Pick::Depth(chosen) => {
                for &depth in VerifyDepth::ALL {
                    let mark = if depth == chosen { PICKED } else { UNPICKED };
                    row(mark, depth.label(), depth == chosen);
                }
            }
            Pick::Delivered { checked, .. } => {
                let mark = if checked { CHECKED } else { UNCHECKED };
                row(mark, Msg::PasswordsDeliveredConfirm, true);
            }
            Pick::Finish {
                eligible,
                chosen,
                at,
            } => {
                for step in eligible.iter() {
                    let mark = if chosen.contains(step) {
                        CHECKED
                    } else {
                        UNCHECKED
                    };
                    row(mark, step.label(), step == at);
                }
            }
        }
        lines.push(Line::default());
        match self.error {
            Some(error) => lines.push(Line::styled(
                error,
                theme.text().fg(theme.level(Level::Error)),
            )),
            None => lines.push(Line::styled(self.keys(), theme.muted())),
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/dialog/choice/tests.rs"]
mod tests;
