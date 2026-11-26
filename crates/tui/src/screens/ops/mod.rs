/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod log;
pub mod preview;
mod render;

pub use self::render::Content;

use std::mem;
use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use vandelay_migrate::flow::api::{AccountRef, ActionOn, FinishStep, FinishSteps, LogLine};
use vandelay_migrate::flow::cli::ActionTarget;
use vandelay_migrate::flow::event::ApiEvent;
use vandelay_migrate::flow::id::{ActionId, StepId, TableId};
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::table::SelectionRef;
use vandelay_migrate::flow::view::{ActionView, Block, DownloadTarget, StepView};
use vandelay_migrate::jobs::{AccountId, VerifyDepth};
use vandelay_migrate::preflight::SampleSize;

use self::log::{Applied, Feed, Follow};
use self::preview::{Ask, Failure, Preview};
use crate::keymap::{
    Binding, Context, Hint, Key, Under, code, ctrl, key, keys, matches, resolve, upper,
};
use crate::screens::step::{self, Command, Handled};
use crate::widgets::input::Input;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Dashboard,
    Account,
    CutoverProxy,
    CutoverDomain,
    Verify,
    Preflight,
}

impl Layout {
    pub const fn of(step: StepId) -> Option<Layout> {
        match step {
            StepId::Dashboard => Some(Layout::Dashboard),
            StepId::AccountDetail => Some(Layout::Account),
            StepId::CutoverProxy => Some(Layout::CutoverProxy),
            StepId::CutoverDomain => Some(Layout::CutoverDomain),
            StepId::Verify => Some(Layout::Verify),
            StepId::Preflight => Some(Layout::Preflight),
            _ => None,
        }
    }

    pub const fn context(self) -> Context {
        match self {
            Layout::Dashboard => Context::Dashboard,
            Layout::Account => Context::Account,
            Layout::CutoverProxy => Context::CutoverProxy,
            Layout::CutoverDomain => Context::CutoverDomain,
            Layout::Verify => Context::Verify,
            Layout::Preflight => Context::Preflight,
        }
    }

    const fn keys(self) -> &'static [Binding<OpsAction>] {
        match self {
            Layout::Dashboard => DASHBOARD_KEYS,
            Layout::Account => ACCOUNT_KEYS,
            Layout::CutoverProxy => PROXY_KEYS,
            Layout::CutoverDomain => CHECKLIST_KEYS,
            Layout::Verify => VERIFY_KEYS,
            Layout::Preflight => PREFLIGHT_KEYS,
        }
    }

    fn hints(self) -> &'static [Hint] {
        self.context().hints()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpsAction {
    RetryFailed,
    Delta,
    Switch,
    Pause,
    Stop,
    Log,
    Preview,
    NextView,
    PreviousView,
    NextPage,
    PreviousPage,
    Goto,
    Back,
    Up,
    Down,
    PageUp,
    PageDown,
    Preflight,
    Dashboard,
    CutoverProxy,
    CutoverDomain,
    Verify,
    Step,
    RunPreflight,
    Provision,
    Run,
    Pipeline,
    RunVerify,
    Finish,
    Rerun,
    ContinueAnyway,
    RetryStep,
    DeltaSweep,
    ConfirmMx,
    AcceptVerify,
    Complete,
    SkipAccount,
    UnskipAccount,
    Downloads,
}

impl OpsAction {
    const fn sends(self) -> &'static [ActionId] {
        match self {
            OpsAction::RetryFailed => &[ActionId::RetryFailed],
            OpsAction::Delta => &[ActionId::Delta],
            OpsAction::Switch => &[ActionId::Switch],
            OpsAction::Pause => &[ActionId::Pause, ActionId::Resume],
            OpsAction::Stop => &[ActionId::Stop],
            OpsAction::RunPreflight => &[ActionId::Preflight],
            OpsAction::Provision => &[ActionId::Provision],
            OpsAction::Run => &[ActionId::Run],
            OpsAction::Pipeline => &[ActionId::Pipeline],
            OpsAction::RunVerify => &[ActionId::Verify],
            OpsAction::Finish => &[ActionId::Finish],
            OpsAction::Rerun => &[ActionId::Rerun],
            OpsAction::ContinueAnyway => &[ActionId::ContinueAnyway],
            OpsAction::RetryStep => &[ActionId::RetryStep],
            OpsAction::DeltaSweep => &[ActionId::DeltaSweep],
            OpsAction::ConfirmMx => &[ActionId::ConfirmMx],
            OpsAction::AcceptVerify => &[ActionId::AcceptVerify],
            OpsAction::Complete => &[ActionId::Complete],
            OpsAction::SkipAccount => &[ActionId::Skip],
            OpsAction::UnskipAccount => &[ActionId::Unskip],
            OpsAction::Log
            | OpsAction::Preview
            | OpsAction::NextView
            | OpsAction::PreviousView
            | OpsAction::NextPage
            | OpsAction::PreviousPage
            | OpsAction::Goto
            | OpsAction::Back
            | OpsAction::Up
            | OpsAction::Down
            | OpsAction::PageUp
            | OpsAction::PageDown
            | OpsAction::Preflight
            | OpsAction::Dashboard
            | OpsAction::CutoverProxy
            | OpsAction::CutoverDomain
            | OpsAction::Verify
            | OpsAction::Step
            | OpsAction::Downloads => &[],
        }
    }
}

keys! { pub DASHBOARD_KEYS, pub DASHBOARD_HINTS: OpsAction;
    "R" RetryFailed "retry the failed selected accounts" - [upper('R')],
    "D" Delta "delta pass on the selected accounts" - [upper('D')],
    "S" Switch "switch every account that can (asks first)" - [upper('S')],
    "p" Pause "pause, or resume when paused" - [key('p')],
    "x" Stop "stop safely" - [key('x')],
    "L" Log "show or hide the log pane" "log" [upper('L')],
    "g" Goto "open an account by address" "open account" [key('g')],
    "^d" Step "discover the accounts on the source" - [ctrl('d')],
    "1" Preflight "pre-flight" - [key('1')],
    "2" Dashboard "run dashboard (2 again reloads it)" - [key('2')],
    "3" CutoverProxy "cutover by proxy" - [key('3')],
    "4" CutoverDomain "cutover by domain checklist" - [key('4')],
    "5" Verify "verify and finish" - [key('5')],
    "c" Step "show the CLI command" "command" [key('c')],
    "enter" Step "next step" - [code(KeyCode::Enter)],
    "esc" Step "back" - [code(KeyCode::Esc)],
    "↑ k" Step "scroll up" - [code(KeyCode::Up), key('k')],
    "↓ j" Step "scroll down" - [code(KeyCode::Down), key('j')],
    "pgup" Step "page up" - [code(KeyCode::PageUp)],
    "pgdn" Step "page down" - [code(KeyCode::PageDown)],
}

keys! { pub ACCOUNT_KEYS, pub ACCOUNT_HINTS: OpsAction;
    "esc" Back "back to the dashboard" "dashboard" [code(KeyCode::Esc)],
    "D" Delta "delta pass on this account" - [upper('D')],
    "S" Switch "switch this account" - [upper('S')],
    "R" Rerun "run this account again (asks first)" - [upper('R')],
    "K" SkipAccount "take this account out of the migration (asks first)" - [upper('K')],
    "U" UnskipAccount "take this account back into the migration" - [upper('U')],
    "p" Pause "pause, or resume when paused" - [key('p')],
    "L" Log "stop or resume following the log" "follow" [upper('L')],
    "v" Preview "show the archive preview instead of the log, or the log again" "preview" [key('v')],
    "t" NextView "next preview: the summary, then each data type" - [key('t')],
    "T" PreviousView "previous preview" - [upper('T')],
    "]" NextPage "next page of the previewed list" - [key(']')],
    "[" PreviousPage "previous page of the previewed list" - [key('[')],
    "↑ k" Up "scroll the log or preview up" - [code(KeyCode::Up), key('k')],
    "↓ j" Down "scroll the log or preview down" - [code(KeyCode::Down), key('j')],
    "pgup" PageUp "log or preview page up" - [code(KeyCode::PageUp)],
    "pgdn" PageDown "log or preview page down" - [code(KeyCode::PageDown)],
    "1" Preflight "pre-flight" - [key('1')],
    "2" Dashboard "run dashboard (2 again reloads it)" - [key('2')],
    "3" CutoverProxy "cutover by proxy" - [key('3')],
    "4" CutoverDomain "cutover by domain checklist" - [key('4')],
    "5" Verify "verify and finish" - [key('5')],
    "c" Step "show the CLI command" "command" [key('c')],
}

macro_rules! screen_keys {
    ($keys:ident, $hints:ident; $($own:tt)*) => {
        keys! { pub $keys, pub $hints: OpsAction;
            $($own)*
            "1" Preflight "pre-flight" - [key('1')],
            "2" Dashboard "run dashboard" - [key('2')],
            "3" CutoverProxy "cutover by proxy" - [key('3')],
            "4" CutoverDomain "cutover by domain checklist" - [key('4')],
            "5" Verify "verify and finish" - [key('5')],
            "c" Step "show the CLI command" "command" [key('c')],
            "enter" Step "next step" - [code(KeyCode::Enter)],
            "esc" Step "back" - [code(KeyCode::Esc)],
            "↑ k" Step "scroll up" - [code(KeyCode::Up), key('k')],
            "↓ j" Step "scroll down" - [code(KeyCode::Down), key('j')],
            "pgup" Step "page up" - [code(KeyCode::PageUp)],
            "pgdn" Step "page down" - [code(KeyCode::PageDown)],
        }
    };
}

screen_keys! { PROXY_KEYS, PROXY_HINTS;
    "g" Step "show the proxy guide" "guide" [key('g')],
    "S" Switch "switch every account that can (asks first)" - [upper('S')],
    "C" ContinueAnyway "continue every waiting account anyway (asks first)" - [upper('C')],
    "T" RetryStep "retry every failed step (asks first)" - [upper('T')],
    "E" AcceptVerify "accept every failed verify or alias loss (asks first)" - [upper('E')],
    "o" Downloads "downloads" "downloads" [key('o')],
}

screen_keys! { CHECKLIST_KEYS, CHECKLIST_HINTS;
    "D" DeltaSweep "final delta pass on a domain" - [upper('D')],
    "M" ConfirmMx "confirm a domain's MX change (asks first)" - [upper('M')],
    "o" Downloads "downloads" "downloads" [key('o')],
}

screen_keys! { VERIFY_KEYS, VERIFY_HINTS;
    "g" Step "show the proxy guide (proxy cutover only)" "guide" [key('g')],
    "V" RunVerify "verify the selected accounts" - [upper('V')],
    "E" AcceptVerify "accept every failed verify or alias loss (asks first)" - [upper('E')],
    "W" Complete "complete every account that can be (asks first)" - [upper('W')],
    "F" Finish "finish the project (asks first)" - [upper('F')],
    "o" Downloads "downloads" "downloads" [key('o')],
}

screen_keys! { PREFLIGHT_KEYS, PREFLIGHT_HINTS;
    "P" RunPreflight "run the pre-flight" - [upper('P')],
    "O" Provision "provision the target" - [upper('O')],
    "R" Run "copy the selected accounts" - [upper('R')],
    "U" Pipeline "run the whole plan unattended" - [upper('U')],
    "--sample" Step SAMPLE_NOTE - [],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GotoAction {
    Open,
    Close,
}

keys! { pub GOTO_KEYS, pub GOTO_HINTS: GotoAction;
    "enter" Open "open the account" "open" [code(KeyCode::Enter)],
    "esc" Close "cancel" "cancel" [code(KeyCode::Esc)],
}

keys! { pub DOMAIN_KEYS, pub DOMAIN_HINTS: GotoAction;
    "enter" Open "act on the domain" "run" [code(KeyCode::Enter)],
    "esc" Close "cancel" "cancel" [code(KeyCode::Esc)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Account,
    Domain(ActionId),
}

macro_rules! sample_shown {
    () => {
        3
    };
}

const _: () = assert!(SampleSize::DEFAULT.get() == sample_shown!());

pub const SAMPLE_NOTE: &str = concat!(
    "pre-flight dry-runs ",
    sample_shown!(),
    " sample accounts; the CLI's --sample N dry-runs N, about N / ",
    sample_shown!(),
    " times slower"
);

const QUIT: &[Key] = &[ctrl('c')];

enum Log {
    None,
    Feed { shown: bool, feed: Feed },
    Follow(Follow),
}

pub struct Ops {
    layout: Layout,
    log: Log,
    entry: Option<(Entry, Input)>,
    log_height: usize,
    preview: Option<Preview>,
    picks: Picks,
    finished: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Picks {
    pub finish: Option<FinishSteps>,
    pub depth: Option<VerifyDepth>,
}

impl Ops {
    pub fn new(view: &StepView) -> Option<Ops> {
        let layout = Layout::of(view.step)?;
        let log = match layout {
            Layout::Dashboard => Log::Feed {
                shown: false,
                feed: Feed::default(),
            },
            Layout::Account => {
                account_of(view).map_or(Log::None, |id| Log::Follow(Follow::new(id)))
            }
            Layout::CutoverProxy | Layout::CutoverDomain | Layout::Verify | Layout::Preflight => {
                Log::None
            }
        };
        Some(Ops {
            layout,
            log,
            entry: None,
            log_height: 0,
            preview: None,
            picks: Picks::default(),
            finished: false,
        })
    }

    pub fn show_picks(&mut self, picks: Picks) {
        self.picks = picks;
    }

    pub fn show_finished(&mut self, finished: bool) {
        self.finished = finished;
    }

    pub fn inherit(&mut self, old: &mut Ops) {
        if self.layout != old.layout {
            return;
        }
        self.entry = old.entry.take();
        match (&self.log, &old.log) {
            (Log::Follow(new), Log::Follow(kept)) if new.account() != kept.account() => {}
            _ => {
                self.log = mem::replace(&mut old.log, Log::None);
                self.preview = old.preview.take();
            }
        }
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn account(&self) -> Option<AccountId> {
        match &self.log {
            Log::Follow(follow) => Some(follow.account()),
            Log::None | Log::Feed { .. } => None,
        }
    }

    pub fn follow(&self) -> Option<&Follow> {
        match &self.log {
            Log::Follow(follow) => Some(follow),
            Log::None | Log::Feed { .. } => None,
        }
    }

    pub fn feed(&self) -> Option<&Feed> {
        match &self.log {
            Log::Feed { shown: true, feed } => Some(feed),
            Log::None | Log::Feed { .. } | Log::Follow(_) => None,
        }
    }

    pub fn context(&self) -> Context {
        match self.entry {
            Some((Entry::Account, _)) => Context::OpsGoto,
            Some((Entry::Domain(_), _)) => Context::OpsDomain,
            None => self.layout.context(),
        }
    }

    pub fn layout_context(&self) -> Context {
        self.layout.context()
    }

    pub fn keys(&self) -> &'static [Binding<OpsAction>] {
        self.layout.keys()
    }

    pub fn under(&self, taken: impl Fn(Key) -> bool) -> Under {
        Under::new(self.layout.context(), self.layout.keys(), taken)
    }

    pub fn reopen_domain(&mut self, action: ActionId, domain: &str) {
        self.entry = Some((Entry::Domain(action), Input::new(domain)));
    }

    pub fn captures_text(&self) -> bool {
        self.entry.is_some()
    }

    pub fn paste(&mut self, text: &str) -> bool {
        match &mut self.entry {
            Some((_, input)) => {
                input.paste(text);
                true
            }
            None => false,
        }
    }

    pub fn poll(&mut self, now: Instant) -> Option<(AccountId, u64)> {
        match &mut self.log {
            Log::Follow(follow) => follow.poll(now),
            Log::None | Log::Feed { .. } => None,
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        let log = self.follow().and_then(Follow::deadline);
        let preview = self.preview.as_ref().and_then(Preview::deadline);
        log.into_iter().chain(preview).min()
    }

    pub fn preview(&self) -> Option<&Preview> {
        self.preview.as_ref()
    }

    pub fn poll_preview(&mut self, now: Instant) -> Option<Ask> {
        self.preview.as_mut()?.poll(now)
    }

    pub fn previewed(&mut self, text: Box<str>) -> bool {
        self.preview
            .as_mut()
            .is_some_and(|preview| preview.apply(text))
    }

    pub fn preview_failed(&mut self, failure: Failure, now: Instant) -> bool {
        self.preview
            .as_mut()
            .is_some_and(|preview| preview.failed(failure, now))
    }

    pub fn logged(&mut self, lines: Vec<LogLine>, next: u64, now: Instant) -> Applied {
        match &mut self.log {
            Log::Follow(follow) => follow.apply(lines, next, now),
            Log::None | Log::Feed { .. } => Applied::Ignored,
        }
    }

    pub fn log_failed(&mut self, error: Box<str>, now: Instant) -> Option<&str> {
        match &mut self.log {
            Log::Follow(follow) => follow.failed(error, now),
            Log::None | Log::Feed { .. } => None,
        }
    }

    pub fn park_feed(&mut self, parked: &mut Feed) {
        if let Log::Feed { feed, .. } = &mut self.log {
            mem::swap(feed, parked);
        }
    }

    pub fn adopt_feed(&mut self, parked: &mut Feed) {
        if let Log::Feed { feed, .. } = &mut self.log
            && feed.lines().is_empty()
        {
            mem::swap(feed, parked);
        }
    }

    pub fn stream(&mut self, event: &ApiEvent) -> bool {
        match &mut self.log {
            Log::Feed { feed, .. } => feed.push(event),
            Log::None | Log::Follow(_) => false,
        }
    }

    pub fn handle(&mut self, view: &StepView, event: KeyEvent) -> Option<Handled> {
        if let Some((entry, input)) = &mut self.entry {
            if matches(QUIT, event) {
                return None;
            }
            let table = match entry {
                Entry::Account => GOTO_KEYS,
                Entry::Domain(_) => DOMAIN_KEYS,
            };
            return Some(match resolve(table, event) {
                Some(GotoAction::Open) => {
                    let typed = input.value().trim();
                    let handled = if typed.is_empty() {
                        Handled::Consumed
                    } else {
                        Handled::Command(match *entry {
                            Entry::Account => {
                                Command::OpenAccount(AccountRef::Address(typed.into()))
                            }
                            Entry::Domain(action) => Command::Action {
                                action,
                                on: ActionOn::Domain(typed.into()),
                            },
                        })
                    };
                    self.entry = None;
                    handled
                }
                Some(GotoAction::Close) => {
                    self.entry = None;
                    Handled::Consumed
                }
                None => {
                    input.handle(event);
                    Handled::Consumed
                }
            });
        }
        let action = resolve(self.layout.keys(), event)?;
        let height = self.log_height.max(1);
        let page = isize::try_from(height).unwrap_or(isize::MAX);
        Some(match action {
            OpsAction::Log => {
                match &mut self.log {
                    Log::Feed { shown, .. } => *shown = !*shown,
                    Log::Follow(follow) => follow.toggle(height),
                    Log::None => {}
                }
                Handled::Consumed
            }
            OpsAction::Preview => {
                self.preview = match (self.preview.take(), self.account()) {
                    (None, Some(account)) => Some(Preview::new(account)),
                    (Some(_), _) | (None, None) => None,
                };
                Handled::Consumed
            }
            OpsAction::NextView => self.browse(Preview::next_view),
            OpsAction::PreviousView => self.browse(Preview::previous_view),
            OpsAction::NextPage => self.browse(Preview::next_page),
            OpsAction::PreviousPage => self.browse(Preview::previous_page),
            OpsAction::Goto => {
                self.entry = Some((Entry::Account, Input::default()));
                Handled::Consumed
            }
            OpsAction::Back => Handled::Command(Command::Go(StepId::Dashboard)),
            OpsAction::Up => self.scroll_log(-1, height),
            OpsAction::Down => self.scroll_log(1, height),
            OpsAction::PageUp => self.scroll_log(-page, height),
            OpsAction::PageDown => self.scroll_log(page, height),
            OpsAction::Preflight => Handled::Command(Command::Go(StepId::Preflight)),
            OpsAction::Dashboard => Handled::Command(Command::Go(StepId::Dashboard)),
            OpsAction::CutoverProxy => Handled::Command(Command::Go(StepId::CutoverProxy)),
            OpsAction::CutoverDomain => Handled::Command(Command::Go(StepId::CutoverDomain)),
            OpsAction::Verify => Handled::Command(Command::Go(StepId::Verify)),
            OpsAction::Step => return None,
            OpsAction::Downloads => {
                downloads(view).next()?;
                Handled::Command(Command::Downloads)
            }
            action => self.send(view, action.sends()),
        })
    }

    fn send(&mut self, view: &StepView, actions: &[ActionId]) -> Handled {
        let Some(&action) = actions
            .iter()
            .find(|&&action| find(view, action).is_some_and(|found| found.enabled))
        else {
            return match actions.iter().find_map(|&action| find(view, action)) {
                Some(&shown) => Handled::Command(Command::Unavailable(shown)),
                None => Handled::Consumed,
            };
        };
        let on = match (action.target(), self.account()) {
            (ActionTarget::Project, _) => ActionOn::Project,
            (ActionTarget::Domain, _) => {
                self.entry = Some((Entry::Domain(action), Input::default()));
                return Handled::Consumed;
            }
            (ActionTarget::Accounts, Some(id)) => {
                ActionOn::Accounts(SelectionRef::Accounts(Box::new([id])))
            }
            (ActionTarget::Accounts, None) if self.layout == Layout::Account => {
                return Handled::Consumed;
            }
            (ActionTarget::Accounts, None) if action.takes_default_selection() => {
                ActionOn::Accounts(SelectionRef::Selection(TableId::Accounts))
            }
            (ActionTarget::Accounts, None) => ActionOn::Accounts(SelectionRef::All),
        };
        Handled::Command(Command::Action { action, on })
    }

    fn browse(&mut self, step: fn(&mut Preview)) -> Handled {
        if let Some(preview) = &mut self.preview {
            step(preview);
        }
        Handled::Consumed
    }

    fn scroll_log(&mut self, delta: isize, height: usize) -> Handled {
        match (&mut self.preview, &mut self.log) {
            (Some(preview), _) => preview.scroll_by(delta, height),
            (None, Log::Follow(follow)) => follow.scroll_by(delta, height),
            (None, Log::None | Log::Feed { .. }) => {}
        }
        Handled::Consumed
    }
}

fn account_of(view: &StepView) -> Option<AccountId> {
    view.blocks.iter().find_map(|block| match block {
        Block::Overrides { account, .. } => Some(*account),
        _ => None,
    })
}

pub fn address(view: &StepView) -> Option<&str> {
    account_of(view)?;
    view.address()
}

pub fn finish_warning(msg: Msg) -> Option<FinishStep> {
    match msg {
        Msg::NoticeFinishArchives => Some(FinishStep::Archives),
        Msg::NoticeFinishVault | Msg::NoticeFinishVaultKeys => Some(FinishStep::Vault),
        _ => None,
    }
}

pub fn find(view: &StepView, action: ActionId) -> Option<&ActionView> {
    view.blocks
        .iter()
        .filter_map(|block| match block {
            Block::Actions { actions } => Some(actions),
            _ => None,
        })
        .flatten()
        .find(|found| found.action == action)
}

pub fn downloads(view: &StepView) -> impl Iterator<Item = DownloadTarget> + '_ {
    view.blocks
        .iter()
        .filter_map(|block| match block {
            Block::Downloads { items } => Some(items),
            _ => None,
        })
        .flatten()
        .filter(|item| item.enabled)
        .map(|item| item.target)
}

pub fn key_label(layout: Layout, action: ActionId) -> Option<&'static str> {
    layout
        .keys()
        .iter()
        .zip(layout.hints())
        .find(|(binding, _)| binding.action.sends().contains(&action))
        .map(|(_, hint)| hint.label)
        .or_else(|| step::key_label(action))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/tui/src/screens/ops/tests.rs"]
mod tests;
