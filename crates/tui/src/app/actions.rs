/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::sync::Arc;
use std::time::Instant;

use ratatui::crossterm::event::KeyEvent;
use vandelay_migrate::flow::api::{
    ActionChoice, ActionOn, ApiError, Confirmation, FileRef, Request,
};
use vandelay_migrate::flow::event::{OutcomeView, PromptView};
use vandelay_migrate::flow::id::{ActionId, StepId};
use vandelay_migrate::flow::table::SelectionRef;
use vandelay_migrate::flow::view::{
    ActionView, Block, CheckStatus, ChoiceView, Confirm as ViewConfirm,
};
use vandelay_migrate::jobs::TaskId;

use super::runner::{Dialog, Pending};
use super::watch::Notice;
use super::{App, Screen};
use crate::exec::Slot;
use crate::job::Job;
use crate::msg::Effects;
use crate::screens::dialog::bulk::{Ask, Bulk, BulkAction};
use crate::screens::dialog::choice::{Choice, Chosen};
use crate::screens::dialog::confirm::{Confirm, ConfirmAction};
use crate::screens::dialog::downloads::{Downloads, Fetch};
use crate::screens::dialog::prompt::{Prompt, Reply};
use crate::screens::ops;
use crate::screens::step::Step;
use crate::text::LOCALE;
use crate::theme::Level;
use crate::widgets::chrome::Flash;

const NOT_ASKED: &str = " not sent, it asks first: press its key again";
const STILL_OUT: &str = " not sent, another request is still out: try again when it is done";
const NOT_NOW: &str = " is not available now";
const NOT_FETCHED: &str = "not fetched, another request is still out: try again when it is done";
const WRITTEN_TO: &str = "written to ";
const TEST_PASSED: &str = "connection test passed";
const SEE_CHECKS: &str = "; see Checks below";

pub(super) fn points_at_checks(flash: &Flash) -> bool {
    flash.text.ends_with(SEE_CHECKS)
}

impl App {
    pub(super) fn choose(&mut self, action: ActionId, on: ActionOn) -> Result<(), ActionOn> {
        let Screen::Project(project) = &self.screen else {
            return Err(on);
        };
        let dialog = if action == ActionId::Skip {
            let address = project.view().and_then(ops::address);
            Dialog::Bulk(Bulk::skip(on, address))
        } else {
            let Some(found) = project.view().and_then(|view| ops::find(view, action)) else {
                return Err(on);
            };
            match found.confirm {
                ViewConfirm::Ask => Dialog::Bulk(Bulk::auto_switch(action, on, found.choice)),
                ViewConfirm::None | ViewConfirm::Required => {
                    let choice = match (found.choice, project.depth()) {
                        (ChoiceView::Depth { .. }, Some(default)) => ChoiceView::Depth { default },
                        (choice, _) => choice,
                    };
                    Dialog::Choice(Choice::new(action, on, choice)?)
                }
            }
        };
        self.dialog = Some(dialog);
        self.keyboard.until_settled();
        Ok(())
    }

    pub(super) fn not_sent(&mut self, action: ActionId, on: &ActionOn, now: Instant) {
        if let (ActionOn::Domain(domain), Screen::Project(project)) = (on, &mut self.screen)
            && let Some(ops) = project.step_mut().and_then(Step::ops_mut)
        {
            ops.reopen_domain(action, domain);
        }
        let mut out = String::new();
        let _ = write!(out, "{}{STILL_OUT}", action.label().text(LOCALE));
        self.flash.set(Level::Warn, out, now);
    }

    pub(super) fn unavailable(&mut self, shown: &ActionView, now: Instant) {
        let mut out = String::new();
        out.push_str(shown.action.label().text(LOCALE));
        match shown.disabled_hint() {
            Some(hint) => {
                out.push_str(": ");
                out.push_str(hint.text(LOCALE));
            }
            None => out.push_str(NOT_NOW),
        }
        self.flash.set(Level::Warn, out, now);
    }

    pub(super) fn ask_confirm(&mut self, confirmation: Confirmation, now: Instant) -> bool {
        if self.leaving.is_some() {
            return false;
        }
        let Some(Pending { request, then }) = self.last.take() else {
            return false;
        };
        let address = self.acted_address(&request);
        match Confirm::new(request, confirmation, address) {
            Ok(mut confirm) => {
                if let Screen::Project(project) = &mut self.screen {
                    if let Some(view) = project.view() {
                        confirm.warn(&view.blocks);
                    }
                    project.idle();
                }
                if self.keys_are_taken() {
                    let mut out = String::new();
                    let _ = write!(out, "{}{NOT_ASKED}", confirm.action().label().text(LOCALE));
                    self.flash.set(Level::Warn, out, now);
                } else {
                    self.dialog = Some(Dialog::Confirm(confirm));
                }
                true
            }
            Err(request) => {
                self.last = Some(Pending { request, then });
                false
            }
        }
    }

    fn acted_address(&self, request: &Request) -> Option<&str> {
        let Screen::Project(project) = &self.screen else {
            return None;
        };
        let Request::Action {
            on: ActionOn::Accounts(SelectionRef::Accounts(ids)),
            ..
        } = request
        else {
            return None;
        };
        let shown = project.account()?;
        if **ids != [shown] {
            return None;
        }
        ops::address(project.view()?)
    }

    pub(super) fn action_key(&mut self, event: KeyEvent, fx: &mut Effects) -> bool {
        match &mut self.dialog {
            Some(Dialog::Confirm(confirm)) => match confirm.handle(event) {
                Some(ConfirmAction::Confirm) => {
                    if let Some(Dialog::Confirm(confirm)) = self.dialog.take() {
                        self.send(confirm.confirmed(), None, fx);
                    }
                    true
                }
                Some(ConfirmAction::Cancel) => {
                    self.dialog = None;
                    true
                }
                Some(ConfirmAction::Typed | ConfirmAction::Erase) => true,
                None => {
                    self.keyboard.until_settled();
                    true
                }
            },
            Some(Dialog::Bulk(bulk)) => match bulk.handle(event) {
                Some(BulkAction::Confirm) => {
                    if let Some(Dialog::Bulk(bulk)) = self.dialog.take() {
                        let (action, on) = match bulk.confirmed() {
                            Ask::Select { table, by, .. } => {
                                self.send_select(table, by, fx);
                                return true;
                            }
                            Ask::Skip(on) => (ActionId::Skip, on),
                            Ask::Untick {
                                step, edits, then, ..
                            } => {
                                self.send(Request::Edit { step, edits }, Some(then), fx);
                                return true;
                            }
                            Ask::AutoSwitch { action, on, choice } => {
                                match Choice::new(action, on, choice) {
                                    Ok(choice) => {
                                        self.dialog = Some(Dialog::Choice(choice));
                                        self.keyboard.until_settled();
                                        return true;
                                    }
                                    Err(on) => (action, on),
                                }
                            }
                        };
                        self.send(
                            Request::Action {
                                action,
                                on,
                                choice: ActionChoice::None,
                                confirm: None,
                            },
                            None,
                            fx,
                        );
                    }
                    true
                }
                Some(BulkAction::Cancel) => {
                    self.dialog = None;
                    true
                }
                None => {
                    self.keyboard.until_settled();
                    true
                }
            },
            Some(Dialog::Choice(choice)) => match choice.handle(event) {
                Chosen::Send(request) => {
                    self.dialog = None;
                    if let (
                        Request::Action {
                            choice: ActionChoice::Depth(depth),
                            ..
                        },
                        Screen::Project(project),
                    ) = (&request, &mut self.screen)
                    {
                        project.chose_depth(*depth);
                    }
                    self.send(request, None, fx);
                    true
                }
                Chosen::Cancel => {
                    self.dialog = None;
                    true
                }
                Chosen::Consumed => true,
                Chosen::Ignored => {
                    self.keyboard.until_settled();
                    true
                }
            },
            Some(Dialog::Prompt(prompt)) => match prompt.handle(event) {
                Reply::Send(request) => {
                    self.answering = Some(prompt.id());
                    self.answer(request, fx);
                    true
                }
                Reply::Hide => {
                    let id = prompt.id();
                    if prompt.takes_answer() {
                        self.hidden.push(id);
                    } else {
                        self.prompts.retain(|view| view.id != id);
                    }
                    self.dialog = None;
                    true
                }
                Reply::Close => {
                    self.dialog = None;
                    true
                }
                Reply::Consumed => true,
                Reply::Ignored => false,
            },
            Some(Dialog::Downloads(downloads)) => match downloads.handle(event) {
                Fetch::Send(request) => {
                    self.dialog = None;
                    self.fetch(request, fx, Instant::now());
                    true
                }
                Fetch::Close => {
                    self.dialog = None;
                    true
                }
                Fetch::Consumed => true,
                Fetch::Ignored => {
                    self.keyboard.until_settled();
                    true
                }
            },
            Some(Dialog::Unlock(_) | Dialog::Quit(_)) | None => false,
        }
    }

    pub(super) fn open_downloads(&mut self) {
        let Screen::Project(project) = &self.screen else {
            return;
        };
        let Some(downloads) = project
            .view()
            .and_then(|view| Downloads::new(ops::downloads(view).collect()))
        else {
            return;
        };
        self.dialog = Some(Dialog::Downloads(downloads));
        self.keyboard.until_settled();
    }

    fn fetch(&mut self, request: Request, fx: &mut Effects, now: Instant) {
        let busy = match &self.screen {
            Screen::Project(project) => project.is_loading(),
            Screen::Start(_) => return,
        };
        if busy || self.embedding || self.action_out() {
            self.flash.set(Level::Warn, NOT_FETCHED, now);
            return;
        }
        self.send(request, None, fx);
    }

    pub(super) fn downloaded(&mut self, file: FileRef, now: Instant) {
        if let Screen::Project(project) = &mut self.screen {
            project.idle();
        }
        if self.keys_are_taken() {
            self.flash_written(&file, now);
        } else {
            self.dialog = Some(Dialog::Downloads(Downloads::written(file)));
            self.keyboard.until_settled();
        }
    }

    pub(super) fn flash_written(&mut self, file: &FileRef, now: Instant) {
        let path = file.path.to_string_lossy();
        let mut out = String::with_capacity(
            file.warnings
                .iter()
                .map(|warning| warning.len() + 2)
                .sum::<usize>()
                + WRITTEN_TO.len()
                + path.len(),
        );
        for warning in &file.warnings {
            out.push_str(warning);
            out.push_str("; ");
        }
        out.push_str(WRITTEN_TO);
        out.push_str(&path);
        let level = if file.warnings.is_empty() {
            Level::Ok
        } else {
            Level::Warn
        };
        self.flash.set(level, out, now);
    }

    fn answer(&mut self, request: Request, fx: &mut Effects) {
        let Screen::Project(project) = &self.screen else {
            return;
        };
        let ticket = self.slots.start(Slot::Prompt);
        fx.spawn(
            ticket,
            Job::Request {
                backend: Arc::clone(project.backend()),
                actor: Arc::clone(&self.actor),
                request: Box::new(request),
            },
        );
    }

    pub(super) fn answered_prompt(&mut self, error: Option<&ApiError>, now: Instant) {
        match error {
            Some(error) => {
                let out = error.msg.render(LOCALE, &error.args);
                self.prompt_failed(out, now);
            }
            None => {
                if let Some(id) = self.answering.take() {
                    self.prompt_closed(id);
                }
            }
        }
    }

    pub(super) fn prompt_failed(&mut self, error: impl Into<Box<str>>, now: Instant) {
        let answering = self.answering.take();
        match &mut self.dialog {
            Some(Dialog::Prompt(prompt))
                if prompt.is_sending() && answering == Some(prompt.id()) =>
            {
                prompt.failed(error);
            }
            _ => self.flash.set(Level::Error, error, now),
        }
    }

    pub(super) fn prompted(&mut self, view: PromptView) {
        match self.prompts.iter_mut().find(|known| known.id == view.id) {
            Some(known) => *known = view,
            None => self.prompts.push(view),
        }
    }

    pub(super) fn prompt_closed(&mut self, id: u64) {
        self.prompts.retain(|view| view.id != id);
        self.hidden.retain(|hidden| *hidden != id);
        if let Some(Dialog::Prompt(prompt)) = &mut self.dialog
            && prompt.id() == id
        {
            if prompt.is_sending() {
                self.dialog = None;
            } else {
                prompt.end();
            }
        }
    }

    pub(super) fn forget_prompts(&mut self) {
        self.prompts.clear();
        self.hidden.clear();
        self.answering = None;
        self.slots.bump(Slot::Prompt);
        if let Some(Dialog::Prompt(prompt)) = &mut self.dialog {
            prompt.end();
        }
    }

    pub(super) fn offer_prompt(&mut self) {
        if self.prompts.is_empty()
            || self.keys_are_taken()
            || self.leaving.is_some()
            || self.embedding
            || self.action_out()
        {
            return;
        }
        if let Some(view) = self
            .prompts
            .iter()
            .find(|view| !self.hidden.contains(&view.id))
        {
            self.dialog = Some(Dialog::Prompt(Prompt::new(view.clone())));
            self.keyboard.until_settled();
        }
    }

    pub(super) fn notify(&mut self, notice: Notice, now: Instant) {
        match notice.level {
            Level::Error => self.flash.pin(notice.level, notice.text),
            Level::Warn | Level::Info | Level::Ok => self.flash.set(notice.level, notice.text, now),
        }
    }

    pub(super) fn finished(&mut self, task: TaskId, outcome: &OutcomeView, now: Instant) {
        if let Some(notice) = self.watching.finished(task, outcome) {
            self.notify(notice, now);
        }
    }

    pub(super) fn tested(&mut self, step: StepId, now: Instant) {
        let Screen::Project(project) = &self.screen else {
            return;
        };
        let Some(view) = project.view().filter(|view| view.step == step) else {
            return;
        };
        let Some(rows) = view.blocks.iter().find_map(|block| match block {
            Block::Checks { rows } => Some(rows),
            _ => None,
        }) else {
            return;
        };
        let worst = [CheckStatus::Error, CheckStatus::Warn]
            .into_iter()
            .find_map(|status| {
                let mut failing = rows.iter().filter(|row| row.status == status);
                failing.next().map(|first| (status, first, failing.count()))
            });
        let Some((status, first, more)) = worst else {
            self.flash.set(Level::Ok, TEST_PASSED, now);
            return;
        };
        let mut out = String::new();
        first.msg.append(LOCALE, &first.args, &mut out);
        if more > 0 {
            let _ = write!(out, " (and {more} more)");
        }
        out.push_str(SEE_CHECKS);
        let level = match status {
            CheckStatus::Error => Level::Error,
            _ => Level::Warn,
        };
        self.flash.set(level, out, now);
    }

    pub(super) fn copies_from_preflight(&self, asked: Option<&Request>) -> bool {
        let Screen::Project(project) = &self.screen else {
            return false;
        };
        matches!(
            asked,
            Some(Request::Action {
                action: ActionId::Run | ActionId::Pipeline,
                ..
            })
        ) && project
            .view()
            .is_some_and(|view| view.step == StepId::Preflight)
    }

    pub(super) fn keys_are_taken(&self) -> bool {
        self.dialog.is_some() || self.context().captures_text()
    }

    pub(super) fn action_out(&self) -> bool {
        self.acting
            .is_some_and(|ticket| self.slots.is_current(&ticket))
    }
}
