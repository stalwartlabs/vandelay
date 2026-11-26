/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::mem;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Margin;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use vandelay_migrate::flow::api::{Request, Secret, UnlockSecret};
use vandelay_migrate::flow::event::{PromptKind, PromptView};
use vandelay_migrate::flow::msg::{Arg, Msg};

use crate::keymap::{code, keys, matches, resolve};
use crate::text::LOCALE;
use crate::theme::{Level, Theme};
use crate::widgets::chrome::{centered, clear_popup};
use crate::widgets::input::Input;

use super::{QUIT_KEY, WIDTH};

const HEIGHT: u16 = 12;
const SECONDS_PER_MINUTE: u64 = 60;
const VALUE: &str = "Value  ";
const FOR_ACCOUNT: &str = "For account ";
const UNLOCK: &str = "The runner's secret store is locked; enter its passphrase to unlock it.";
const SENDING: &str = "sending";
const ENDED: &str = "This request closed: it was answered elsewhere, its run ended or the connection to the runner restarted. What was typed here is discarded.";
const ENDED_KEYS: &str = "esc close";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptAction {
    Send,
    Hide,
}

keys! { pub PROMPT_KEYS, pub PROMPT_HINTS: PromptAction;
    "enter" Send "send" "send" [code(KeyCode::Enter)],
    "esc" Hide "answer later" "later" [code(KeyCode::Esc)],
}

pub enum Reply {
    Send(Request),
    Hide,
    Close,
    Consumed,
    Ignored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Asking,
    Sending,
    Ended,
}

pub struct Prompt {
    view: PromptView,
    input: Option<Input>,
    error: Option<Box<str>>,
    state: State,
}

impl Prompt {
    pub fn new(view: PromptView) -> Prompt {
        let input = match view.kind {
            PromptKind::Secret { .. } | PromptKind::Unlock => Some(Input::masked("")),
            PromptKind::DeviceCode { .. } => None,
        };
        Prompt {
            view,
            input,
            error: None,
            state: State::Asking,
        }
    }

    pub fn id(&self) -> u64 {
        self.view.id
    }

    pub fn takes_answer(&self) -> bool {
        self.input.is_some()
    }

    pub fn handle(&mut self, event: KeyEvent) -> Reply {
        if matches(QUIT_KEY, event) {
            return Reply::Ignored;
        }
        match (resolve(PROMPT_KEYS, event), self.state) {
            (Some(PromptAction::Hide), State::Ended) => Reply::Close,
            (Some(PromptAction::Hide), _) => Reply::Hide,
            (Some(PromptAction::Send), State::Asking) => self.send(),
            (None, State::Asking) => {
                if let Some(input) = &mut self.input {
                    input.handle(event);
                }
                Reply::Consumed
            }
            (Some(PromptAction::Send) | None, State::Sending | State::Ended) => Reply::Consumed,
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let (Some(input), State::Asking) = (&mut self.input, self.state) {
            input.paste(text);
        }
    }

    pub fn is_sending(&self) -> bool {
        self.state == State::Sending
    }

    pub fn failed(&mut self, error: impl Into<Box<str>>) {
        self.state = State::Asking;
        self.error = Some(error.into());
    }

    pub fn end(&mut self) {
        self.state = State::Ended;
        self.input = None;
        self.error = None;
    }

    fn send(&mut self) -> Reply {
        let Some(input) = &mut self.input else {
            return Reply::Hide;
        };
        if input.is_empty() {
            return Reply::Consumed;
        }
        let value = Secret::new(mem::take(&mut *input.take_secret()));
        let request = match &self.view.kind {
            PromptKind::Secret { key, .. } => Request::ProvideSecret {
                prompt: self.view.id,
                key: key.clone(),
                value,
            },
            PromptKind::Unlock => Request::Unlock {
                secret: UnlockSecret::Passphrase(value),
            },
            PromptKind::DeviceCode { .. } => return Reply::Hide,
        };
        self.state = State::Sending;
        self.error = None;
        Reply::Send(request)
    }

    pub fn render(&mut self, frame: &mut Frame, theme: &Theme) {
        let popup = centered(frame.area(), WIDTH, HEIGHT);
        clear_popup(frame, popup, theme);
        let mut title = String::from(" ");
        title.push_str(Msg::UiPrompts.text(LOCALE));
        title.push(' ');
        let block = theme.popup_block(title, theme.accent);
        let inner = block.inner(popup).inner(Margin::new(1, 0));
        frame.render_widget(block, popup);
        let mut lines = Vec::with_capacity(usize::from(HEIGHT));
        if self.state == State::Ended {
            if let PromptKind::Secret { key, .. } = &self.view.kind {
                lines.push(Line::styled(&**key, theme.muted()));
            }
            lines.push(Line::styled(ENDED, theme.text()));
            lines.push(Line::default());
            lines.push(Line::styled(ENDED_KEYS, theme.strong()));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            return;
        }
        match (&self.view.address, self.view.account) {
            (Some(address), _) => {
                let mut out = String::with_capacity(FOR_ACCOUNT.len() + address.len());
                out.push_str(FOR_ACCOUNT);
                out.push_str(address);
                lines.push(Line::styled(out, theme.strong()));
            }
            (None, Some(account)) => {
                let mut out = String::new();
                let _ = write!(out, "{FOR_ACCOUNT}{}", account.get());
                lines.push(Line::styled(out, theme.strong()));
            }
            (None, None) => {}
        }
        match &self.view.kind {
            PromptKind::DeviceCode {
                url,
                code,
                expires_in,
                message,
            } => {
                let mut out = String::new();
                Msg::UiPromptDeviceCode.append(
                    LOCALE,
                    &[Arg::Text(url.clone()), Arg::Text(code.clone())],
                    &mut out,
                );
                lines.push(Line::styled(out, theme.text()));
                let mut expires = String::new();
                let minutes = expires_in.div_ceil(SECONDS_PER_MINUTE);
                let noun = if minutes == 1 { "minute" } else { "minutes" };
                let _ = write!(
                    expires,
                    "The code expires {minutes} {noun} after it was issued."
                );
                lines.push(Line::styled(expires, theme.muted()));
                if let Some(message) = message {
                    lines.push(Line::default());
                    lines.push(Line::styled(&**message, theme.muted()));
                }
            }
            PromptKind::Secret { key, label } => {
                lines.push(Line::styled(label.text(LOCALE), theme.text()));
                lines.push(Line::styled(&**key, theme.muted()));
            }
            PromptKind::Unlock => lines.push(Line::styled(UNLOCK, theme.text())),
        }
        if let Some(input) = &mut self.input {
            let width = inner
                .width
                .saturating_sub(u16::try_from(VALUE.len()).unwrap_or(0));
            let mut line = input.line(theme, width, self.state == State::Asking);
            line.spans.insert(0, Span::styled(VALUE, theme.title()));
            lines.push(Line::default());
            lines.push(line);
        }
        lines.push(Line::default());
        if self.state == State::Sending {
            lines.push(Line::styled(SENDING, theme.muted()));
        } else if let Some(error) = &self.error {
            lines.push(Line::styled(
                &**error,
                theme.text().fg(theme.level(Level::Error)),
            ));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/dialog/prompt/tests.rs"]
mod tests;
