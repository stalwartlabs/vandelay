/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use vandelay_engine::logging::{AuthPrompt, LogLevel, RunTag};
use zeroize::Zeroizing;

use crate::flow::api;
use crate::flow::event::{ApiEvent, PromptKind, PromptView};
use crate::flow::msg::Msg;
use crate::flow::ops::address;
use crate::jobs::AccountId;
use crate::plan::Plan;
use crate::project::ProjectError;
use crate::runner::attempt::account_of;
use crate::runner::hub::Hub;
use crate::runner::secrets::{Answer, AskReply};

use super::Dispatcher;

pub(super) const ASK_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(super) struct Asks {
    pending: Vec<Pending>,
    codes: Vec<Shown>,
}

#[derive(Debug)]
struct Shown {
    prompt: u64,
    tag: RunTag,
    expires: Option<Instant>,
}

#[derive(Debug)]
struct Pending {
    key: Box<str>,
    prompt: u64,
    account: Option<AccountId>,
    waiters: Vec<Waiter>,
    unwatched_since: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Provided {
    Answered,
    NotAsked,
    PlanChanged,
}

#[derive(Debug)]
pub(super) struct Waiter {
    pub(super) run: u32,
    pub(super) reply: AskReply,
}

impl Asks {
    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

impl Pending {
    fn watched(&mut self, watched: bool, now: Instant) {
        if watched {
            self.unwatched_since = None;
        } else {
            self.unwatched_since.get_or_insert(now);
        }
    }

    fn expired(&self, now: Instant) -> bool {
        self.unwatched_since
            .is_some_and(|since| now.saturating_duration_since(since) >= ASK_GRACE)
    }

    fn close(self, hub: &mut Hub, answer: Answer) {
        for waiter in self.waiters {
            let _ = waiter.reply.send(Err(answer));
        }
        hub.close_prompt(self.prompt);
    }
}

impl Dispatcher {
    pub(super) fn address_of(&mut self, account: Option<AccountId>) -> Option<Box<str>> {
        let id = account?;
        match address::source_address(&self.reader, id) {
            Ok(address) => address,
            Err(error) => {
                let mut text = String::new();
                let _ = write!(text, "source address of account {id} not read: {error}");
                self.log(account, LogLevel::Warn, text.into_boxed_str());
                None
            }
        }
    }

    pub(super) fn ask_secret(
        &mut self,
        key: Box<str>,
        label: Msg,
        account: Option<AccountId>,
        plan: &Arc<Plan>,
        waiter: Waiter,
    ) -> Result<(), ProjectError> {
        if let Some(answered) = self.vault.answered(&key, Arc::clone(plan))? {
            let _ = waiter.reply.send(Ok(answered));
            return Ok(());
        }
        if !plan.same_secret_section(&self.plan.resolved, &key) {
            let _ = waiter.reply.send(Err(Answer::PlanChanged));
            return Ok(());
        }
        if let Some(pending) = self.asks.pending.iter_mut().find(|p| p.key == key) {
            pending.waiters.push(waiter);
            return Ok(());
        }
        self.prompts = self.prompts.saturating_add(1);
        let prompt = Box::new(PromptView {
            id: self.prompts,
            account,
            address: self.address_of(account),
            kind: PromptKind::Secret {
                key: key.clone(),
                label,
            },
        });
        self.hub
            .publish_sticky(|seq| ApiEvent::Prompt { seq, prompt });
        let unwatched_since = (!self.hub.watching(account)).then(Instant::now);
        self.asks.pending.push(Pending {
            key,
            prompt: self.prompts,
            account,
            waiters: vec![waiter],
            unwatched_since,
        });
        Ok(())
    }

    pub(super) fn provide_secret(
        &mut self,
        prompt: u64,
        key: &str,
        value: &api::Secret,
    ) -> Result<Provided, ProjectError> {
        let Some(at) = self
            .asks
            .pending
            .iter()
            .position(|p| p.prompt == prompt && *p.key == *key)
        else {
            return Ok(Provided::NotAsked);
        };
        if self.plan_changed() {
            self.asks
                .pending
                .swap_remove(at)
                .close(&mut self.hub, Answer::PlanChanged);
            return Ok(Provided::PlanChanged);
        }
        let answered = self.vault.answer(
            key,
            Zeroizing::new(value.expose().to_owned()),
            Arc::clone(&self.plan.resolved),
        )?;
        let pending = self.asks.pending.swap_remove(at);
        for waiter in pending.waiters {
            let _ = waiter.reply.send(Ok(answered.clone()));
        }
        self.hub.close_prompt(pending.prompt);
        Ok(Provided::Answered)
    }

    pub(super) fn close_changed_asks(&mut self, after: &Plan) {
        let before = &self.plan.resolved;
        for pending in self
            .asks
            .pending
            .extract_if(.., |p| !before.same_secret_section(after, &p.key))
        {
            pending.close(&mut self.hub, Answer::PlanChanged);
        }
    }

    pub(super) fn fail_unwatched_asks(&mut self, now: Instant) {
        if self.asks.is_empty() {
            return;
        }
        for pending in &mut self.asks.pending {
            pending.watched(self.hub.watching(pending.account), now);
        }
        for pending in self.asks.pending.extract_if(.., |p| p.expired(now)) {
            pending.close(&mut self.hub, Answer::Unattended);
        }
    }

    pub(super) fn end_asks(&mut self, run: u32) {
        for pending in self.asks.pending.extract_if(.., |p| {
            p.waiters.retain(|waiter| waiter.run != run);
            p.waiters.is_empty()
        }) {
            pending.close(&mut self.hub, Answer::Unattended);
        }
        self.close_codes(|shown| shown.tag.run == run);
    }

    pub(super) fn show_device_code(&mut self, tag: RunTag, prompt: AuthPrompt) {
        let AuthPrompt::DeviceCode {
            url,
            code,
            expires_in,
            message,
        } = prompt;
        let account = account_of(tag);
        let address = self.address_of(account);
        self.close_codes(|shown| shown.tag == tag);
        self.prompts = self.prompts.saturating_add(1);
        let prompt = Box::new(PromptView {
            id: self.prompts,
            account,
            address,
            kind: PromptKind::DeviceCode {
                url,
                code,
                expires_in: expires_in.as_secs(),
                message,
            },
        });
        self.hub
            .publish_sticky(|seq| ApiEvent::Prompt { seq, prompt });
        self.asks.codes.push(Shown {
            prompt: self.prompts,
            tag,
            expires: Instant::now().checked_add(expires_in),
        });
    }

    pub(super) fn device_code_done(&mut self, tag: RunTag) {
        self.close_codes(|shown| shown.tag == tag);
    }

    pub(super) fn expire_device_codes(&mut self, now: Instant) {
        self.close_codes(|shown| shown.expires.is_some_and(|expires| expires <= now));
    }

    fn close_codes(&mut self, ended: impl FnMut(&mut Shown) -> bool) {
        for shown in self.asks.codes.extract_if(.., ended) {
            self.hub.close_prompt(shown.prompt);
        }
    }
}
