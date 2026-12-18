/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use vandelay_migrate::control::presence::HELD_POLL;
use vandelay_migrate::control::{Control, EventFilter, Presence, RemoteControl};
use vandelay_migrate::flow::api::{
    AccountRef, Actor, ApiError, ApiErrorKind, OverrideEdit, ProjectEntry, Request, Response,
    Secret,
};
use vandelay_migrate::flow::backend::Backend;
use vandelay_migrate::flow::event::{ApiEvent, PromptKind, PromptView};
use vandelay_migrate::flow::id::StepId;
use vandelay_migrate::flow::msg::Msg;
use vandelay_migrate::flow::session::Session;
use vandelay_migrate::flow::value::FieldEdit;
use vandelay_migrate::flow::view::{Block, Issue, Level};
use vandelay_migrate::jobs::AccountId;
use vandelay_migrate::plan::{Plan, Scope, is_slot_key};
use vandelay_migrate::project::atomic::{Access, write_atomic};
use vandelay_migrate::project::lock::ProjectLock;
use vandelay_migrate::project::runner_file::RunnerKind;
use vandelay_migrate::project::{ProjectDir, ProjectError};
use vandelay_migrate::runner::{Ended, EnvSecrets, Runner, RunnerMode, Subscription};
use vandelay_migrate::secrets::{Unlock, VaultFile};
use zeroize::Zeroizing;

use crate::config::Served;
use crate::destination::Destination;

const HELD_PATIENCE: Duration = Duration::from_secs(2);
const REPLAY_WAIT: Duration = Duration::from_millis(300);
const WATCH_THREAD: &str = "runner-watch";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Free,
    Held,
    Attached { mode: RunnerKind, pid: u32 },
    Embedded,
}

impl Hold {
    pub const fn runs(self) -> bool {
        matches!(self, Hold::Attached { .. } | Hold::Embedded)
    }
}

#[derive(Debug)]
struct Link {
    hold: Hold,
    backend: Backend,
    runner: Mutex<Option<Runner>>,
}

impl Link {
    fn attached(remote: RemoteControl) -> Link {
        Link {
            hold: Hold::Attached {
                mode: remote.mode(),
                pid: remote.pid(),
            },
            backend: Backend::Control(Control::Remote(remote)),
            runner: Mutex::new(None),
        }
    }

    fn serves(&self, remote: &RemoteControl) -> bool {
        matches!(&self.backend, Backend::Control(Control::Remote(attached)) if attached == remote)
    }

    fn served(&self, actor: &Actor, request: Request) -> Result<Response, ProjectError> {
        match (&self.backend, &request) {
            (Backend::Session(session), Request::Query { table, query }) => {
                Ok(session.query(*table, query))
            }
            _ => self.backend.request(actor, request),
        }
    }

    fn session(hold: Hold, session: Session) -> Link {
        Link {
            hold,
            backend: Backend::Session(session),
            runner: Mutex::new(None),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unlocked {
    Opened,
    Already,
}

#[derive(Debug)]
pub enum UnlockFailed {
    Mismatch,
    Empty,
    Held,
    Project(ProjectError),
    Api(ApiError),
}

impl From<ApiError> for UnlockFailed {
    fn from(error: ApiError) -> UnlockFailed {
        UnlockFailed::Api(error)
    }
}

impl From<ProjectError> for UnlockFailed {
    fn from(error: ProjectError) -> UnlockFailed {
        UnlockFailed::Project(error)
    }
}

impl From<&UnlockFailed> for ApiError {
    fn from(failed: &UnlockFailed) -> ApiError {
        match failed {
            UnlockFailed::Mismatch => ApiError::new(
                ApiErrorKind::Usage,
                Msg::UiPassphraseMismatch,
                Box::default(),
            ),
            UnlockFailed::Empty => {
                ApiError::new(ApiErrorKind::Usage, Msg::UiRequestRefused, Box::default())
            }
            UnlockFailed::Held => ApiError::new(ApiErrorKind::Busy, Msg::ErrorBusy, Box::default()),
            UnlockFailed::Project(error) => ApiError::from(error),
            UnlockFailed::Api(error) => error.clone(),
        }
    }
}

#[derive(Debug)]
pub struct Slot {
    pub id: Box<str>,
    pub dir: PathBuf,
    scope: Scope,
    root: Option<PathBuf>,
    link: Mutex<Arc<Link>>,
    starting: Mutex<()>,
    writes: Mutex<()>,
}

#[derive(Debug)]
pub enum Answered {
    Sent,
    Gone,
    Moved {
        prompt: Box<PromptView>,
        plan: Box<Plan>,
    },
    Failed(Box<ApiError>),
}

impl Slot {
    fn links(&self) -> MutexGuard<'_, Arc<Link>> {
        self.link.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn link(&self) -> Arc<Link> {
        self.links().clone()
    }

    pub fn hold(&self) -> Hold {
        self.links().hold
    }

    pub const fn scope(&self) -> Scope {
        self.scope
    }

    pub(crate) fn writing(&self) -> MutexGuard<'_, ()> {
        self.writes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn edit(&self, actor: &Actor, step: StepId, mut edits: Vec<FieldEdit>) -> Response {
        let _writing = self.writing();
        let response = self.write_held(
            actor,
            Request::Edit {
                step,
                edits: edits.clone(),
            },
        );
        let hidden: Vec<Issue> = match &response {
            Response::Step(view) => view
                .issues
                .iter()
                .filter_map(|issue| match issue.field {
                    Some(field)
                        if issue.level == Level::Error
                            && issue.msg == Msg::IssueNotVisible
                            && edits.iter().any(|edit| edit.field == field)
                            && !view.blocks.iter().any(|block| {
                                matches!(block, Block::Fields { fields, .. }
                                    if fields.iter().any(|shown| shown.id == field))
                            }) =>
                    {
                        Some(Issue {
                            level: Level::Warn,
                            ..issue.clone()
                        })
                    }
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        if hidden.is_empty() {
            return response;
        }
        edits.retain(|edit| hidden.iter().all(|issue| issue.field != Some(edit.field)));
        let mut response = self.write_held(actor, Request::Edit { step, edits });
        if let Response::Step(view) = &mut response {
            view.issues.extend(hidden);
        }
        response
    }

    pub fn override_account(
        &self,
        actor: &Actor,
        account: AccountId,
        edits: Vec<OverrideEdit>,
    ) -> Response {
        let account = AccountRef::Id(account);
        self.write(actor, Request::Override { account, edits })
    }

    pub fn write(&self, actor: &Actor, request: Request) -> Response {
        let _writing = self.writing();
        self.write_held(actor, request)
    }

    fn write_held(&self, actor: &Actor, request: Request) -> Response {
        match self.current() {
            Ok(link) => self.request_on(link, actor, request),
            Err(error) => Response::Error(Box::new(error)),
        }
    }

    pub fn shown_plan(&self) -> Option<Plan> {
        self.plan().ok().flatten()
    }

    pub fn subscribe(&self, after: Option<u64>) -> Option<Subscription> {
        let link = self.current().ok()?;
        let Backend::Control(control) = &link.backend else {
            return None;
        };
        control.subscribe(EventFilter::default(), after).ok()
    }

    pub fn prompts(&self) -> Vec<PromptView> {
        match self.current() {
            Ok(link) => match &link.backend {
                Backend::Control(control) => pending(control),
                Backend::Session(_) => Vec::new(),
            },
            Err(_) => Vec::new(),
        }
    }

    pub fn answer(
        &self,
        actor: &Actor,
        id: u64,
        key: &str,
        shown: &str,
        value: Secret,
    ) -> Answered {
        let Ok(link) = self.current() else {
            return Answered::Gone;
        };
        let Backend::Control(control) = &link.backend else {
            return Answered::Gone;
        };
        if !is_slot_key(key) {
            return Answered::Gone;
        }
        let Some(prompt) = pending(control).into_iter().find(|prompt| {
            prompt.id == id
                && matches!(&prompt.kind, PromptKind::Secret { key: asked, .. } if **asked == *key)
        }) else {
            return Answered::Gone;
        };
        let plan = match self.required_plan() {
            Ok(plan) => plan,
            Err(error) => return Answered::Failed(Box::new(ApiError::from(&error))),
        };
        if Destination::of(Some(&plan), key).token() != shown {
            return Answered::Moved {
                prompt: Box::new(prompt),
                plan: Box::new(plan),
            };
        }
        let request = Request::ProvideSecret {
            prompt: id,
            key: key.into(),
            value,
        };
        match control.request(actor, request) {
            Ok(Response::Done { .. }) => Answered::Sent,
            Ok(Response::Error(error)) => Answered::Failed(error),
            Ok(_) => Answered::Failed(Box::new(ApiError::new(
                ApiErrorKind::Usage,
                Msg::UiRequestRefused,
                Box::default(),
            ))),
            Err(error) => Answered::Failed(Box::new(ApiError::from(&error))),
        }
    }

    fn required_plan(&self) -> Result<Plan, ProjectError> {
        let path = ProjectDir::new(&self.dir).plan();
        match fs::read_to_string(&path) {
            Ok(text) => Plan::parse(&text),
            Err(source) => Err(ProjectError::Io { path, source }),
        }
    }

    fn plan(&self) -> Result<Option<Plan>, ProjectError> {
        let path = ProjectDir::new(&self.dir).plan();
        match fs::read_to_string(&path) {
            Ok(text) => Plan::parse(&text).map(Some),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(source) => Err(ProjectError::Io { path, source }),
        }
    }

    pub fn request(&self, actor: &Actor, request: Request) -> Response {
        match self.current() {
            Ok(link) => self.request_on(link, actor, request),
            Err(error) => Response::Error(Box::new(error)),
        }
    }

    fn request_on(&self, link: Arc<Link>, actor: &Actor, request: Request) -> Response {
        let retry = link.hold.runs().then(|| request.clone());
        let response = match (link.served(actor, request), retry) {
            (Ok(response), _) => response,
            (Err(ProjectError::RunnerClosed), Some(request)) => {
                match self.retire(&link).and_then(|()| self.resolve()) {
                    Ok(current) => current
                        .served(actor, request)
                        .unwrap_or_else(|error| failure(&error)),
                    Err(error) => Response::Error(Box::new(error)),
                }
            }
            (Err(error), _) => failure(&error),
        };
        match response {
            Response::Error(error) if error.msg == Msg::ErrorNeedsRunner && self.finished() => {
                failure(&ProjectError::Finished)
            }
            response => response,
        }
    }

    fn current(&self) -> Result<Arc<Link>, ApiError> {
        let link = self.link();
        match link.hold {
            Hold::Free | Hold::Held => self.resolve(),
            Hold::Attached { .. } | Hold::Embedded => Ok(link),
        }
    }

    fn retire(&self, closed: &Arc<Link>) -> Result<(), ApiError> {
        if closed.hold != Hold::Embedded {
            return Ok(());
        }
        let _starting = self.starting.lock().unwrap_or_else(PoisonError::into_inner);
        if !Arc::ptr_eq(&self.link(), closed) {
            return Ok(());
        }
        let runner = closed
            .runner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(runner) = runner {
            let _ = runner.join();
        }
        let free = Link::session(Hold::Free, self.bound()?);
        let mut links = self.links();
        if Arc::ptr_eq(&links, closed) {
            *links = Arc::new(free);
        }
        Ok(())
    }

    fn resolve(&self) -> Result<Arc<Link>, ApiError> {
        let current = self.link();
        let patience = match current.hold {
            Hold::Embedded => return Ok(current),
            Hold::Held => Duration::ZERO,
            Hold::Free | Hold::Attached { .. } => HELD_PATIENCE,
        };
        let presence =
            Presence::observe(&self.dir, patience).map_err(|error| ApiError::from(&error))?;
        let link = match (presence, current.hold) {
            (Presence::Free, Hold::Free) | (Presence::Held, Hold::Held) => return Ok(current),
            (Presence::Remote(remote), Hold::Attached { .. }) if current.serves(&remote) => {
                return Ok(current);
            }
            (Presence::Remote(remote), _) => Link::attached(remote),
            (Presence::Free, _) => Link::session(Hold::Free, self.bound()?),
            (Presence::Held, _) => Link::session(Hold::Held, self.bound()?),
        };
        let mut links = self.links();
        if Arc::ptr_eq(&links, &current) {
            *links = Arc::new(link);
        }
        Ok(links.clone())
    }

    fn bound(&self) -> Result<Session, ApiError> {
        Session::new(self.root.clone())
            .open(self.dir.clone())
            .map(|(session, _)| session)
    }

    pub fn vault(&self) -> Result<VaultFile, ProjectError> {
        let path = ProjectDir::new(&self.dir).vault();
        match path.try_exists() {
            Ok(true) => Ok(VaultFile::Present),
            Ok(false) => Ok(VaultFile::Missing),
            Err(source) => Err(ProjectError::Io { path, source }),
        }
    }

    fn finished(&self) -> bool {
        ProjectDir::new(&self.dir).finished().unwrap_or(false)
    }

    pub fn head(&self) -> (Hold, Option<VaultFile>) {
        let hold = self.hold();
        let unlockable = match hold {
            Hold::Free if !self.finished() => Some(self.vault().unwrap_or(VaultFile::Missing)),
            Hold::Free | Hold::Held | Hold::Attached { .. } | Hold::Embedded => None,
        };
        (hold, unlockable)
    }

    pub fn unlock(
        self: &Arc<Self>,
        actor: &Actor,
        passphrase: Zeroizing<String>,
        repeat: Option<Zeroizing<String>>,
    ) -> Result<Unlocked, UnlockFailed> {
        if passphrase.is_empty() {
            return Err(UnlockFailed::Empty);
        }
        let _writing = self.writing();
        let _starting = self.starting.lock().unwrap_or_else(PoisonError::into_inner);
        let current = self.resolve()?;
        match current.hold {
            Hold::Embedded | Hold::Attached { .. } => return Ok(Unlocked::Already),
            Hold::Held => return Err(UnlockFailed::Held),
            Hold::Free => {}
        }
        let project = ProjectDir::new(&self.dir);
        if project.finished()? {
            return Err(ProjectError::Finished.into());
        }
        let unlock = project.prepare_vault(|vault| match vault {
            VaultFile::Missing if repeat.as_deref() != Some(&*passphrase) => {
                Err(UnlockFailed::Mismatch)
            }
            VaultFile::Present | VaultFile::Missing => Ok(Unlock::Passphrase(passphrase)),
        })?;
        let mut runner = match Runner::open(&self.dir, RunnerMode::Embedded, &unlock, env_secrets())
        {
            Err(ProjectError::Busy { .. }) => {
                thread::sleep(HELD_POLL);
                Runner::open(&self.dir, RunnerMode::Embedded, &unlock, env_secrets())?
            }
            opened => opened?,
        };
        runner.adopt_unsaved(actor, &current.backend)?;
        runner.serve_control()?;
        let ended = runner.ended();
        let link = Arc::new(Link {
            hold: Hold::Embedded,
            backend: Backend::Control(runner.control()),
            runner: Mutex::new(Some(runner)),
        });
        self.watch(ended, &link)?;
        *self.links() = link;
        Ok(Unlocked::Opened)
    }

    fn watch(self: &Arc<Self>, ended: Ended, link: &Arc<Link>) -> Result<(), ProjectError> {
        let slot = Arc::downgrade(self);
        let link = Arc::downgrade(link);
        thread::Builder::new()
            .name(WATCH_THREAD.into())
            .spawn(move || {
                ended.wait();
                if let (Some(slot), Some(link)) = (slot.upgrade(), link.upgrade()) {
                    let _ = slot.retire(&link);
                }
            })
            .map(drop)
            .map_err(|source| ProjectError::Spawn {
                what: WATCH_THREAD,
                source,
            })
    }

    pub fn upload(&self, actor: &Actor, text: &str) -> Response {
        let _writing = self.writing();
        let plan = match Plan::parse(text) {
            Ok(plan) => plan,
            Err(error) => return failure(&error),
        };
        let project = ProjectDir::new(&self.dir);
        let link = match self.resolve() {
            Ok(link) => link,
            Err(error) => return Response::Error(Box::new(error)),
        };
        match project.finished() {
            Ok(false) => {}
            Ok(true) => return failure(&ProjectError::Finished),
            Err(error) => return failure(&error),
        }
        match link.hold {
            Hold::Free => drafted(&self.dir, plan),
            Hold::Held => failure(&ProjectError::Busy {
                path: project.lock(),
            }),
            Hold::Attached { .. } | Hold::Embedded => self.reload(actor, &project, plan),
        }
    }

    fn reload(&self, actor: &Actor, project: &ProjectDir, plan: Plan) -> Response {
        let checked = plan
            .scope
            .matches_project(self.scope)
            .and_then(|()| plan.validate().map_err(ProjectError::PlanInvalid));
        let path = project.plan();
        let previous = checked.and_then(|()| {
            let previous = fs::read(&path).ok();
            plan.save(&path).map(|_| previous)
        });
        let previous = match previous {
            Ok(previous) => previous,
            Err(error) => return failure(&error),
        };
        let reloaded = self.request(actor, Request::ReloadPlan);
        if !matches!(reloaded, Response::Error(_)) {
            return reloaded;
        }
        if self.hold().runs() {
            drop(self.request(actor, Request::DiscardPlanChanges));
            return reloaded;
        }
        let Ok(lock) = ProjectLock::acquire(project) else {
            return reloaded;
        };
        if let Some(previous) = previous
            && let Err(error) = write_atomic(&path, &previous, Access::Shared)
        {
            return failure(&error);
        }
        drop(lock);
        drafted(&self.dir, plan)
    }

    fn halt(&self) -> Option<Runner> {
        let runner = self
            .link()
            .runner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let _ = runner.control().stop();
        Some(runner)
    }
}

fn pending(control: &Control) -> Vec<PromptView> {
    let Ok(subscription) = control.subscribe(EventFilter::default(), None) else {
        return Vec::new();
    };
    let upto = subscription.seq();
    let wait = match control {
        Control::Local(_) => Duration::ZERO,
        Control::Remote(_) => REPLAY_WAIT,
    };
    let mut prompts: Vec<PromptView> = Vec::new();
    while let Ok(event) = subscription.events().recv_timeout(wait) {
        if event.seq() > upto {
            break;
        }
        match event {
            ApiEvent::Prompt { prompt, .. } => prompts.push(*prompt),
            ApiEvent::PromptClosed { id, .. } => prompts.retain(|prompt| prompt.id != id),
            _ => {}
        }
    }
    prompts
}

fn drafted(dir: &Path, plan: Plan) -> Response {
    let saved = ProjectDir::new(dir).edit_draft(|draft| {
        *draft.plan = plan;
        Ok(())
    });
    match saved {
        Ok(saved) => Response::Done {
            warnings: saved.warnings,
        },
        Err(error) => failure(&error),
    }
}

fn failure(error: &ProjectError) -> Response {
    Response::Error(Box::new(ApiError::from(error)))
}

fn env_secrets() -> EnvSecrets {
    Arc::new(|name: &str| env::var(name).ok().map(Zeroizing::new))
}

#[derive(Debug)]
pub struct Projects {
    served: Served,
    slots: Mutex<HashMap<Box<str>, Arc<Slot>>>,
}

impl Projects {
    pub fn new(served: Served) -> Projects {
        Projects {
            served,
            slots: Mutex::default(),
        }
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<Box<str>, Arc<Slot>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn draft(&self) -> Session {
        match &self.served {
            Served::Root(root) => Session::new(Some(root.clone())),
            Served::Project(_) => Session::new(None),
        }
    }

    pub fn root(&self) -> Option<&Path> {
        match &self.served {
            Served::Root(root) => Some(root),
            Served::Project(_) => None,
        }
    }

    pub fn single(&self) -> Option<&Path> {
        match &self.served {
            Served::Root(_) => None,
            Served::Project(dir) => Some(dir),
        }
    }

    pub fn get(&self, id: &str) -> Option<Arc<Slot>> {
        self.slots().get(id).cloned()
    }

    pub fn register(&self, session: Session, entry: &ProjectEntry) -> Result<Arc<Slot>, ApiError> {
        if let Some(slot) = self.registered(entry)? {
            return Ok(slot);
        }
        let link = match Presence::observe(&entry.dir, HELD_PATIENCE)
            .map_err(|error| ApiError::from(&error))?
        {
            Presence::Free => Link::session(Hold::Free, session),
            Presence::Held => Link::session(Hold::Held, session),
            Presence::Remote(remote) => Link::attached(remote),
        };
        let slot = Arc::new(Slot {
            id: entry.id.clone(),
            dir: entry.dir.clone(),
            scope: entry.scope,
            root: self.root().map(Path::to_path_buf),
            link: Mutex::new(Arc::new(link)),
            starting: Mutex::new(()),
            writes: Mutex::new(()),
        });
        let mut slots = self.slots();
        if let Some(existing) = slots.get(&*entry.id) {
            return match existing.dir == entry.dir {
                true => Ok(existing.clone()),
                false => Err(duplicate()),
            };
        }
        slots.insert(entry.id.clone(), slot.clone());
        Ok(slot)
    }

    fn registered(&self, entry: &ProjectEntry) -> Result<Option<Arc<Slot>>, ApiError> {
        match self.slots().get(&*entry.id) {
            Some(slot) if slot.dir != entry.dir => Err(duplicate()),
            Some(slot) => Ok(Some(slot.clone())),
            None => Ok(None),
        }
    }

    pub fn open(
        &self,
        draft: &Session,
        dir: PathBuf,
    ) -> Result<(Arc<Slot>, ProjectEntry), ApiError> {
        let (session, entry) = draft.open(dir)?;
        let slot = self.register(session, &entry)?;
        Ok((slot, entry))
    }

    pub fn halt(&self) -> Vec<Runner> {
        let slots: Vec<Arc<Slot>> = self.slots().values().cloned().collect();
        slots.iter().filter_map(|slot| slot.halt()).collect()
    }
}

fn duplicate() -> ApiError {
    ApiError::new(
        ApiErrorKind::Refused,
        Msg::UiProjectIdDuplicate,
        Box::default(),
    )
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/web/src/projects/tests.rs"]
mod tests;
