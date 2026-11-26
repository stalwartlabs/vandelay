/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Margin;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use vandelay_migrate::flow::api::{ActionChoice, ActionOn, Confirmation, FinishSteps, Request};
use vandelay_migrate::flow::id::ActionId;
use vandelay_migrate::flow::msg::{Arg, Msg as FlowMsg};
use vandelay_migrate::flow::table::SelectionRef;
use vandelay_migrate::flow::view::Block;
use vandelay_migrate::jobs::VerifyDepth;

use crate::keymap::{Context, code, key, keys, resolve, upper};
use crate::screens::ops::finish_warning;
use crate::text::{self, LOCALE};
use crate::theme::{Level, Theme};
use crate::widgets::chrome::{centered, clear_popup, wrap_lines};

use super::WIDTH;

const CHROME_ROWS: u16 = 4;
const GUTTER: u16 = 4;
const EVERY: &str = ", every account that can";
const PROMPT: &str = "Y confirm    esc cancel";
const SAME_COUNT: &str = "The accounts changed since you were asked.";
const MAX_DIGITS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    Confirm,
    Cancel,
    Erase,
    Typed,
}

keys! { pub CONFIRM_KEYS, pub CONFIRM_HINTS: ConfirmAction;
    "Y" Confirm "confirm" "confirm" [upper('Y')],
    "esc n" Cancel "cancel" "cancel" [code(KeyCode::Esc), key('n')],
}

keys! { pub TYPED_KEYS, pub TYPED_HINTS: ConfirmAction;
    "0-9" Typed "type the account count" "type the count" [],
    "enter" Confirm "confirm once the count is typed" "confirm" [code(KeyCode::Enter)],
    "bksp" Erase "erase a digit" - [code(KeyCode::Backspace)],
    "esc" Cancel "cancel" "cancel" [code(KeyCode::Esc)],
}

pub struct Confirm {
    request: Request,
    action: ActionId,
    confirmation: Confirmation,
    was: Option<u32>,
    address: Option<Box<str>>,
    typed: Option<Typed>,
    warnings: Vec<FlowMsg>,
}

#[derive(Default)]
struct Typed {
    digits: String,
    wrong: bool,
}

impl Confirm {
    pub fn new(
        request: Request,
        confirmation: Confirmation,
        address: Option<&str>,
    ) -> Result<Confirm, Request> {
        match request {
            Request::Action {
                action, confirm, ..
            } => Ok(Confirm {
                request,
                action,
                confirmation,
                was: confirm.map(|sent| sent.count),
                address: address.map(Box::from),
                typed: matches!(action, ActionId::Finish | ActionId::Complete).then(Typed::default),
                warnings: Vec::new(),
            }),
            request => Err(request),
        }
    }

    pub fn warn(&mut self, blocks: &[Block]) {
        let Some(steps) = self.finish_steps() else {
            return;
        };
        self.warnings
            .extend(blocks.iter().filter_map(|block| match block {
                Block::Notice { msg, .. } => {
                    let step = finish_warning(*msg)?;
                    steps.contains(step).then_some(*msg)
                }
                _ => None,
            }));
    }

    pub fn action(&self) -> ActionId {
        self.action
    }

    pub fn finish_steps(&self) -> Option<FinishSteps> {
        match &self.request {
            Request::Action {
                choice: ActionChoice::Finish { steps },
                ..
            } => Some(*steps),
            _ => None,
        }
    }

    pub fn depth(&self) -> Option<VerifyDepth> {
        match &self.request {
            Request::Action {
                choice: ActionChoice::Depth(depth),
                ..
            } => Some(*depth),
            _ => None,
        }
    }

    pub fn context(&self) -> Context {
        match self.typed {
            Some(_) => Context::ConfirmTyped,
            None => Context::Confirm,
        }
    }

    pub fn handle(&mut self, event: KeyEvent) -> Option<ConfirmAction> {
        let Some(typed) = &mut self.typed else {
            return resolve(CONFIRM_KEYS, event);
        };
        if let KeyCode::Char(digit @ '0'..='9') = event.code
            && event.modifiers.difference(KeyModifiers::SHIFT).is_empty()
        {
            if typed.digits.len() < MAX_DIGITS {
                typed.digits.push(digit);
            }
            typed.wrong = false;
            return Some(ConfirmAction::Typed);
        }
        match resolve(TYPED_KEYS, event)? {
            ConfirmAction::Confirm => {
                let mut count = String::new();
                let _ = write!(count, "{}", self.confirmation.count);
                if typed.digits == count {
                    return Some(ConfirmAction::Confirm);
                }
                typed.wrong = true;
                Some(ConfirmAction::Typed)
            }
            ConfirmAction::Erase => {
                typed.digits.pop();
                typed.wrong = false;
                Some(ConfirmAction::Typed)
            }
            action => Some(action),
        }
    }

    pub fn confirmed(self) -> Request {
        let mut request = self.request;
        request.set_confirm(self.confirmation);
        request
    }

    fn body(&self, out: &mut String) {
        out.push_str(self.action.label().text(LOCALE));
        let mut every = false;
        if let Request::Action { on, .. } = &self.request {
            match (on, &self.address) {
                (ActionOn::Domain(domain), _) => {
                    let _ = write!(out, " for {domain}");
                }
                (_, Some(address)) => {
                    let _ = write!(out, " for {address}");
                }
                (ActionOn::Accounts(SelectionRef::All), None) => every = true,
                (ActionOn::Accounts(_) | ActionOn::Project, None) => {}
            }
        }
        out.push_str(" acts on ");
        text::accounts(out, u64::from(self.confirmation.count));
        if every {
            out.push_str(EVERY);
        }
        out.push('.');
        if let Some(no_undo) = self.action.no_undo() {
            out.push(' ');
            out.push_str(no_undo.text(LOCALE));
            out.push('.');
        }
    }

    fn chosen(&self, out: &mut String) {
        let Request::Action { choice, .. } = &self.request else {
            return;
        };
        match choice {
            ActionChoice::Depth(depth) => out.push_str(depth.label().text(LOCALE)),
            ActionChoice::PasswordsDelivered => {
                out.push_str(FlowMsg::PasswordsDeliveredConfirm.text(LOCALE));
            }
            ActionChoice::Finish { steps } => {
                for (at, step) in steps.iter().enumerate() {
                    if at > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(step.label().text(LOCALE));
                }
            }
            ActionChoice::None | ActionChoice::Sample(_) => {}
        }
    }

    pub fn render(&self, frame: &mut Frame, theme: &Theme) {
        let width = usize::from(WIDTH.min(frame.area().width).saturating_sub(GUTTER).max(1));
        let (mut body, mut chosen, mut changed) = (String::new(), String::new(), String::new());
        self.body(&mut body);
        self.chosen(&mut chosen);
        match self.was {
            Some(was) if was == self.confirmation.count => changed.push_str(SAME_COUNT),
            Some(was) => {
                let _ = write!(changed, "The count changed: it was {was}.");
            }
            None => {}
        }
        let warn = theme.text().fg(theme.level(Level::Warn));
        let mut lines = Vec::new();
        for (part, style) in [
            (&body, theme.text()),
            (&chosen, theme.muted()),
            (&changed, warn),
        ] {
            if !part.is_empty() {
                lines.extend(wrap_lines(part, width).map(|row| Line::styled(row, style)));
            }
        }
        for warning in &self.warnings {
            lines
                .extend(wrap_lines(warning.text(LOCALE), width).map(|row| Line::styled(row, warn)));
        }
        let height = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .saturating_add(CHROME_ROWS)
            .saturating_add(
                self.typed
                    .as_ref()
                    .map_or(0, |typed| 1 + u16::from(typed.wrong)),
            );
        let popup = centered(frame.area(), WIDTH, height);
        clear_popup(frame, popup, theme);
        let mut title = String::from(" ");
        FlowMsg::UiConfirmTitle.append(LOCALE, &[Arg::Msg(self.action.label())], &mut title);
        title.push(' ');
        let block = theme.popup_block(title, theme.level(Level::Warn));
        let inner = block.inner(popup).inner(Margin::new(1, 0));
        frame.render_widget(block, popup);
        lines.push(Line::default());
        match &self.typed {
            Some(typed) => {
                let mut prompt = String::new();
                let _ = write!(
                    prompt,
                    "Type {} and press enter to confirm",
                    self.confirmation.count
                );
                lines.push(Line::styled(prompt, theme.strong()));
                let mut field = String::with_capacity(typed.digits.len() + 3);
                field.push_str("> ");
                field.push_str(&typed.digits);
                field.push('_');
                lines.push(Line::styled(field, theme.text()));
                if typed.wrong {
                    let mut wrong = String::new();
                    let _ = write!(wrong, "Wrong count: type {}", self.confirmation.count);
                    lines.push(Line::styled(
                        wrong,
                        theme.text().fg(theme.level(Level::Error)),
                    ));
                }
            }
            None => lines.push(Line::styled(PROMPT, theme.strong())),
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/dialog/confirm/tests.rs"]
mod tests;
