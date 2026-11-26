/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufWriter, IsTerminal, Read, Stderr, StdinLock, Write};
use std::mem;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf, absolute};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use time::OffsetDateTime;
use vandelay_engine::error::ExitStatus;
use vandelay_migrate::control::{Control, EventFilter, RemoteControl};
use vandelay_migrate::flow::api::{
    Actor, ApiError, Confirmation, ProjectEntry, Request, Response, Secret as ProvidedSecret, Side,
    UnlockSecret,
};
use vandelay_migrate::flow::audit::AuditRecord;
use vandelay_migrate::flow::detect::Found;
use vandelay_migrate::flow::error::{FieldError, FlowError};
use vandelay_migrate::flow::event::{ApiEvent, PromptKind, PromptView};
use vandelay_migrate::flow::fields::FieldId;
use vandelay_migrate::flow::id::{ActionId, DownloadKind, StepId};
use vandelay_migrate::flow::msg::{Locale, Msg};
use vandelay_migrate::flow::serve::{Stage, ViewCtx};
use vandelay_migrate::flow::session::Session;
use vandelay_migrate::flow::status::StatusDoc;
use vandelay_migrate::flow::steps::StartDraft;
use vandelay_migrate::flow::table::{Page, TableQuery};
use vandelay_migrate::flow::value::FieldEdit;
use vandelay_migrate::flow::view::{CheckRow, StepView};
use vandelay_migrate::jobs::{AccountId, FailureKind, TaskId};
use vandelay_migrate::plan::{Plan, Scope};
use vandelay_migrate::project::lock::ProjectLock;
use vandelay_migrate::project::runner_file::RunnerKind;
use vandelay_migrate::project::{ProjectDir, ProjectError};
use vandelay_migrate::runner::{Ending, EnvSecrets, Leftover, Runner, RunnerMode, Subscription};
use vandelay_migrate::scheduler::TaskWatch;
use vandelay_migrate::secrets::password::EXPORT_PASSPHRASE_MIN_CHARS;
use vandelay_migrate::secrets::{Unlock, Vault, VaultFile};
use vandelay_migrate::state::StateStore;
use vandelay_migrate::state::page::domain_checklist;
use vandelay_migrate::state::task_end::TaskEnd;
use zeroize::Zeroizing;

use super::super::interrupt::{Interrupt, Target};
use super::super::secret::Secret;
use super::action::ActionCall;
use super::follow::{Sent, Stops};
use super::form::FormId;
use super::{AuditFormat, Invocation, Listing, TableFormat, render};

const PASSPHRASE_ENV: &str = "VANDELAY_SECRETS_PASSPHRASE";
const PASSPHRASE_PROMPT: &str = "secret store passphrase";
const PASSPHRASE_REPEAT: &str = "repeat the new secret store passphrase";
const EXPORT_PASSPHRASE_PROMPT: &str = "passphrase for the temporary passwords file";
const EXPORT_PASSPHRASE_REPEAT: &str = "repeat the passphrase for the temporary passwords file";
const EXPORT_OPEN_HINT: &str = "the file is encrypted with age: open it with `age -d` (or any age-compatible tool) and the passphrase";
const EXPORT_PASSPHRASE_ADVICE: &str =
    "choose a passphrase other than the secret store passphrase: whoever opens the file needs it";
const PASSPHRASE_FILE_MAX: usize = 4096;
const STOP_POLL: Duration = Duration::from_millis(100);
const STOP_PROBE: Duration = Duration::from_secs(1);
const STOP_PROBE_MISSES: u8 = 2;
const STOP_SETTLE: Duration = Duration::from_secs(10);
const STOP_CONFIRM: Duration = Duration::from_secs(2);
const NO_RUNNER: &str = "no runner is running for this project";
const RUNNER_STOPPED: &str = "no runner is running for this project any more";
const STOP_WAITING: &str = "waiting for the running tasks to finish and the runner to exit, pid";
const STOP_WAIT_HINT: &str = "Ctrl-C stops waiting, the runner keeps stopping";
const EMBEDDED_STOPPED: &str = "the runner has stopped; the interface that embedded it may still hold the project for a moment, and releases it at the latest when it exits";
const UNANSWERED: &str =
    "waiting for the running tasks to finish; the unanswered prompt fails them";
pub(super) const NOTHING_TO_RUN: &str = "nothing to run for the selected accounts";
const PREFLIGHT_NOT_SHOWN: &str = "the pre-flight report could not be shown: ";
pub(super) const RESOLVE_ATTEMPTS: usize = 2;
pub(super) const STOPPED_WITH_WORK: &str =
    "the runner was stopped with work left; run again to continue";
const NOT_YET_EXPORTED: &str = "not yet exported; retried by the next export";
const COPIED_WITH_FAILURES: &str =
    "some objects failed to copy; running the copy again retries them";
const NO_TTY_SECRET: &str =
    "set it to an env: or file: reference before running unattended, or run on a TTY to be asked";
const NO_TTY_UNLOCK: &str =
    "unlock it with `vandelay migrate secrets unlock` first, or run on a TTY to be asked";
const USER_VARS: [&str; 2] = ["USER", "USERNAME"];
const HOST_VARS: [&str; 2] = ["HOSTNAME", "COMPUTERNAME"];
const HOST_FILE: &str = "/etc/hostname";
const UNKNOWN_USER: &str = "unknown";
const UNKNOWN_HOST: &str = "localhost";

pub struct Migrate {
    pub(super) project: PathBuf,
    pub(super) key_file: Option<PathBuf>,
    pub(super) invocation: Invocation,
}

pub(super) enum Failed {
    Api(ApiError),
    Shown(ExitStatus),
}

impl From<ApiError> for Failed {
    fn from(error: ApiError) -> Failed {
        Failed::Api(error)
    }
}

impl From<ProjectError> for Failed {
    fn from(error: ProjectError) -> Failed {
        Failed::Api(ApiError::from(&error))
    }
}

impl From<&FlowError> for Failed {
    fn from(error: &FlowError) -> Failed {
        Failed::Api(ApiError::from(error))
    }
}

type Outcome = Result<ExitStatus, Failed>;

pub(super) struct ProjectCli {
    pub(super) project: ProjectDir,
    key_file: Option<PathBuf>,
    pub(super) actor: Actor,
}

impl Migrate {
    pub(in crate::cli) fn run(self) -> ExitStatus {
        let Migrate {
            project,
            key_file,
            invocation,
        } = self;
        let cli = ProjectCli {
            project: ProjectDir::new(project),
            key_file,
            actor: actor(),
        };
        let outcome = match invocation {
            Invocation::Edits { form, edits } => cli.edit(form, edits),
            Invocation::Runner(call) => cli.through_runner(call),
            Invocation::Opened(request) => cli.opened(request),
            Invocation::Detect { input, side } => cli.detect(&input, side),
            Invocation::Status { json } => cli.status(json),
            Invocation::Audit(format) => cli.audit(format),
            Invocation::Listing(listing) => cli.listed(listing),
            Invocation::Guide(guide) => {
                let mut out = String::new();
                guide.write_markdown(Locale::En, &mut out);
                print!("{out}");
                Ok(ExitStatus::Ok)
            }
            Invocation::WipeSecrets => cli.wipe(),
            Invocation::TempPasswords { passphrase_file } => {
                cli.temp_passwords(passphrase_file.as_deref())
            }
            Invocation::Serve => cli.serve(),
        };
        match outcome {
            Ok(status) | Err(Failed::Shown(status)) => status,
            Err(Failed::Api(error)) => {
                let mut out = String::new();
                render::error(&mut out, &error);
                eprint!("{out}");
                error.kind.exit_status()
            }
        }
    }
}

impl ProjectCli {
    fn session(&self) -> Result<(Session, ProjectEntry), Failed> {
        Ok(Session::new(None).open(self.project.root().to_path_buf())?)
    }

    fn edit(&self, form: Option<FormId>, edits: Vec<(StepId, Vec<FieldEdit>)>) -> Outcome {
        if form == Some(FormId::Init) && !self.project.plan().exists() {
            let dir = self.project.root().to_path_buf();
            let (_, entry) = Session::new(None).create(dir, init_scope(&edits)?)?;
            println!("{}", entry.dir.display());
            return Ok(ExitStatus::Ok);
        }
        let (session, entry) = self.session()?;
        let mut session = Bound::new(self, session)?;
        if edits.is_empty() {
            let mut out = String::new();
            for step in form
                .into_iter()
                .flat_map(FormId::steps)
                .filter(|step| step.in_scope(entry.scope))
            {
                if let Response::Step(view) = answered(session.request(Request::Step { step })?)? {
                    render::step(&mut out, &view);
                }
            }
            print!("{out}");
            return Ok(ExitStatus::Ok);
        }
        if let Some(view) = self.precheck(&edits)? {
            return Ok(rejected(&view));
        }
        let mut warnings = String::new();
        for (step, edits) in edits {
            if let Response::Step(view) = answered(session.request(Request::Edit { step, edits })?)?
            {
                if view.has_error() {
                    return Ok(rejected(&view));
                }
                warnings.clear();
                render::apply_warnings(&mut warnings, &view);
                eprint!("{warnings}");
            }
        }
        eprintln!("{}", Msg::UiSaved.text(Locale::En));
        Ok(ExitStatus::Ok)
    }

    fn precheck(&self, edits: &[(StepId, Vec<FieldEdit>)]) -> Result<Option<StepView>, Failed> {
        if edits.len() < 2 {
            return Ok(None);
        }
        let (mut plan, _) = self.project.load_plan()?;
        let (state, _) = StateStore::open_read_only(&self.project.state())?;
        let mut detected = Found::load(&state)?;
        for (step, edits) in edits {
            plan.reachable(*step)?;
            let ctx = ViewCtx::new(Stage::Project, &[], &detected);
            let edited = plan.edit(*step, edits.clone(), ctx)?;
            if edited.pending.is_some() && edited.unconfirmed.is_empty() {
                return Ok(Some(edited.view));
            }
            detected.retain(|found| {
                edits.iter().all(|edit| edit.field != found.field)
                    && !edited.detected.contains(&found.field)
            });
        }
        Ok(None)
    }

    fn opened(&self, request: Request) -> Outcome {
        let (session, _) = self.session()?;
        let tested = Tested::of(&request);
        let response = answered(Bound::new(self, session)?.request(request)?)?;
        Ok(tested.print(&response))
    }

    fn detect(&self, input: &str, side: Side) -> Outcome {
        let start = Session::new(None);
        let bound = match self.project.plan().exists() {
            true => Some(start.open(self.project.root().to_path_buf())?.0),
            false => None,
        };
        let session = bound.as_ref().unwrap_or(&start);
        let mut line = String::new();
        let response = session.detect(input, side, &mut |probe| {
            line.clear();
            render::check(&mut line, &CheckRow::from(probe));
            print!("{line}");
        })?;
        let Response::Step(view) = response else {
            return Ok(ExitStatus::Ok);
        };
        if view.has_error() {
            return Ok(rejected(&view));
        }
        let mut out = String::new();
        render::detection(&mut out, &view);
        print!("{out}");
        Ok(ExitStatus::Ok)
    }
}

fn init_scope(edits: &[(StepId, Vec<FieldEdit>)]) -> Result<Scope, Failed> {
    let missing = || FlowError::Field {
        field: FieldId::Scope,
        error: FieldError::Required,
    };
    let edit = edits
        .iter()
        .flat_map(|(_, edits)| edits)
        .find(|edit| edit.field == FieldId::Scope)
        .ok_or_else(|| Failed::from(&missing()))?;
    let error = |error| {
        Failed::from(&FlowError::Field {
            field: FieldId::Scope,
            error,
        })
    };
    let value = FieldId::Scope
        .spec()
        .kind
        .accept(edit.value.clone())
        .map_err(error)?;
    StartDraft::parse_scope(&value).map_err(error)
}

fn rejected(view: &StepView) -> ExitStatus {
    let mut out = String::new();
    view.issues
        .iter()
        .for_each(|issue| render::issue(&mut out, issue));
    eprint!("{out}");
    ExitStatus::Usage
}

fn answered(response: Response) -> Result<Response, Failed> {
    match response {
        Response::Error(error) => Err(Failed::Api(*error)),
        response => Ok(response),
    }
}

struct Bound<'a> {
    dir: &'a Path,
    actor: &'a Actor,
    session: Session,
    runner: Option<Control>,
}

impl<'a> Bound<'a> {
    fn new(cli: &'a ProjectCli, session: Session) -> Result<Bound<'a>, Failed> {
        let dir = cli.project.root();
        Ok(Bound {
            dir,
            actor: &cli.actor,
            session,
            runner: Control::connect(dir)?,
        })
    }

    fn request(&mut self, request: Request) -> Result<Response, Failed> {
        if let Some(control) = &self.runner {
            match control.request(self.actor, request.clone()) {
                Err(ProjectError::RunnerClosed) => self.runner = Control::connect(self.dir)?,
                answer => return Ok(answer?),
            }
        }
        match &self.runner {
            Some(control) => Ok(control.request(self.actor, request)?),
            None => Ok(self.session.request(request)),
        }
    }
}

impl ProjectCli {
    fn through_runner(&self, call: ActionCall) -> Outcome {
        let ActionCall {
            mut request,
            wait,
            plan,
        } = call;
        let action = request.action();
        let run = action == Some(ActionId::Run);
        let foreground_run = run || action == Some(ActionId::Pipeline);
        let project = &self.project;
        if action != Some(ActionId::Stop) && project.plan().exists() && project.finished()? {
            match (&request, &plan) {
                (
                    Request::Download {
                        kind: DownloadKind::TemporaryPasswords,
                        ..
                    },
                    None,
                ) => {}
                (
                    Request::Inspect { .. } | Request::Report { .. } | Request::Download { .. },
                    None,
                ) => {
                    return self.opened(request);
                }
                _ => return Err(ProjectError::Finished.into()),
            }
        }
        if let Some(plan) = plan {
            self.load_plan(&plan)?;
        }
        self.session()?;
        let terminal = Terminal::stdin();
        if action == Some(ActionId::Stop) {
            return self.stop_runner(wait, request, terminal);
        }
        for _ in 0..RESOLVE_ATTEMPTS {
            let Some(control) = RemoteControl::connect(project.root())? else {
                break;
            };
            if let Sent::Answered(status) =
                self.sent(&control, &mut request, Console::terminal(terminal))?
            {
                return Ok(status);
            }
        }
        let unlock = self.prepare(Prompt::Tty)?;
        let stops = match &request {
            Request::Action { on, .. } if foreground_run => Stops::of(on),
            _ => Stops::Every,
        };
        let worked = foreground_run
            .then(|| TaskWatch::open(project).and_then(|watch| watch.attempt_mark()))
            .transpose()?;
        let since = OffsetDateTime::now_utc();
        let tested = Tested::of(&request);
        let Served {
            runner,
            control,
            subscription,
            response,
        } = served(
            project,
            &unlock,
            &self.actor,
            request,
            &mut Console::terminal(terminal),
        )?;
        Interrupt::install(Target::Runner(control.clone()));
        let Response::Accepted { tasks, accounts } = &response else {
            let status = tested.print(&response);
            drop(subscription);
            shut(&control, runner)?;
            return Ok(status);
        };
        let mut out = String::new();
        for task in tasks {
            let _ = writeln!(out, "{task}");
        }
        print!("{out}");
        let Followed {
            answered,
            preflight,
            checked,
            mut finished,
        } = follow(subscription, &control, &self.actor, terminal);
        let end = runner.join()?;
        if run && tasks.is_empty() && finished.is_empty() {
            println!("{NOTHING_TO_RUN}");
        }
        if checked {
            self.print_preflight(since);
        }
        out.clear();
        let stopped_at = stops.report(&end.stops, &mut out);
        eprint!("{out}");
        let failed = match worked {
            Some(mark) => {
                let mut run_tasks = TaskWatch::open(project)?.worked_pipeline(mark)?;
                run_tasks.extend_from_slice(tasks);
                unattended_failure(project, &run_tasks, stopped_at)?
            }
            None => {
                let refused_at = Stops::RefusedLogins.exit_status(&end.stops);
                unattended_failure(project, tasks, worse(preflight, refused_at))?
            }
        };
        let touched = (!foreground_run).then(|| {
            let mut touched = accounts.to_vec();
            touched.sort_unstable();
            touched
        });
        let stopped = end.ending == Ending::StoppedWithWork;
        if stopped {
            eprintln!("{STOPPED_WITH_WORK}");
        }
        finished.sort_unstable();
        finished.dedup();
        let partial = partial_copies(project, &finished)?;
        out.clear();
        let waiting = waiting(
            project,
            touched.as_deref(),
            &end.leftovers,
            &partial,
            &mut out,
        )?;
        eprint!("{out}");
        Ok(match answered {
            Prompted::Unanswerable => ExitStatus::Usage,
            Prompted::Answered if failed != ExitStatus::Ok => failed,
            Prompted::Answered if stopped => ExitStatus::Interrupted,
            Prompted::Answered => waiting,
        })
    }
}

pub(super) struct Served {
    pub runner: Runner,
    pub control: Control,
    pub subscription: Subscription,
    pub response: Response,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Terminal {
    Interactive,
    Piped,
}

impl Terminal {
    fn stdin() -> Terminal {
        if io::stdin().is_terminal() {
            Terminal::Interactive
        } else {
            Terminal::Piped
        }
    }
}

pub(super) struct Console<R, W> {
    pub terminal: Terminal,
    pub input: R,
    pub output: W,
}

impl Console<StdinLock<'static>, Stderr> {
    fn terminal(terminal: Terminal) -> Self {
        Console {
            terminal,
            input: io::stdin().lock(),
            output: io::stderr(),
        }
    }
}

impl<R: BufRead, W: Write> Console<R, W> {
    pub(super) fn confirm(
        &mut self,
        request: &Request,
        error: &ApiError,
        confirmation: Confirmation,
    ) -> Result<Confirmation, Failed> {
        let mut text = String::new();
        error.msg.append(render::LOCALE, &error.args, &mut text);
        if let Request::Action { action, .. } = request
            && let Some(no_undo) = action.no_undo()
        {
            text.push_str("; ");
            no_undo.append(render::LOCALE, &[], &mut text);
        }
        if self.terminal == Terminal::Piped {
            let _ = writeln!(self.output, "{text}; add --confirm {confirmation}");
            return Err(Failed::Shown(ExitStatus::Usage));
        }
        let _ = write!(self.output, "{text}: ");
        let _ = self.output.flush();
        text.clear();
        let _ = self.input.read_line(&mut text);
        if text.trim().parse::<u32>() != Ok(confirmation.count) {
            let _ = writeln!(self.output, "not confirmed");
            return Err(Failed::Shown(ExitStatus::Usage));
        }
        Ok(confirmation)
    }
}

impl ProjectCli {
    fn stop_runner(&self, wait: bool, mut request: Request, terminal: Terminal) -> Outcome {
        let project = &self.project;
        if !ProjectLock::is_held(project)? {
            eprintln!("{NO_RUNNER}");
            return Ok(ExitStatus::Ok);
        }
        let settle = Instant::now() + STOP_SETTLE;
        let mut free_since = None;
        loop {
            if !ProjectLock::is_held(project)? {
                if free_since.get_or_insert_with(Instant::now).elapsed() >= STOP_CONFIRM {
                    eprintln!("{RUNNER_STOPPED}");
                    return Ok(ExitStatus::Ok);
                }
                thread::sleep(STOP_POLL);
                continue;
            }
            free_since = None;
            if let Some(control) = RemoteControl::connect(project.root())?
                && let Sent::Answered(status) =
                    self.sent(&control, &mut request, Console::terminal(terminal))?
            {
                if wait && status == ExitStatus::Ok {
                    eprintln!("{STOP_WAITING} {}; {STOP_WAIT_HINT}", control.pid());
                    let embedded = control.mode() == RunnerKind::Embedded;
                    let mut probe = Instant::now() + STOP_PROBE;
                    let mut misses = 0;
                    while ProjectLock::is_held(project)? {
                        if embedded && Instant::now() >= probe {
                            misses = match control.request(&self.actor, request.clone()) {
                                Err(ProjectError::RunnerClosed | ProjectError::RunnerLost) => {
                                    misses + 1
                                }
                                _ => 0,
                            };
                            if misses == STOP_PROBE_MISSES {
                                eprintln!("{EMBEDDED_STOPPED}");
                                break;
                            }
                            probe = Instant::now() + STOP_PROBE;
                        }
                        thread::sleep(STOP_POLL);
                    }
                }
                return Ok(status);
            }
            if Instant::now() >= settle {
                return Err(ProjectError::Busy {
                    path: project.lock(),
                }
                .into());
            }
            thread::sleep(STOP_POLL);
        }
    }
}

pub(super) fn served<R: BufRead, W: Write>(
    project: &ProjectDir,
    unlock: &Unlock,
    actor: &Actor,
    mut request: Request,
    console: &mut Console<R, W>,
) -> Result<Served, Failed> {
    loop {
        let mut runner = Runner::open(
            project.root(),
            RunnerMode::Foreground,
            unlock,
            env_secrets(),
        )?;
        runner.serve_control()?;
        let control = runner.control();
        let answered = control
            .subscribe(EventFilter::default(), Some(runner.first_seq()))
            .and_then(|subscription| {
                requested(
                    &control,
                    &subscription,
                    actor,
                    request.clone(),
                    console.terminal,
                )
                .map(|response| (subscription, response))
            });
        let error = match answered {
            Ok((_, Some(Response::Error(error)))) => error,
            Ok((_, None)) => {
                shut(&control, runner)?;
                return Err(Failed::Shown(ExitStatus::Usage));
            }
            Ok((subscription, Some(response))) => {
                return Ok(Served {
                    runner,
                    control,
                    subscription,
                    response,
                });
            }
            Err(error) => {
                shut(&control, runner)?;
                return Err(error.into());
            }
        };
        shut(&control, runner)?;
        let Some(confirmation) = error.confirmation() else {
            return Err(Failed::Api(*error));
        };
        request.set_confirm(console.confirm(&request, &error, confirmation)?);
    }
}

pub(super) fn shut(control: &Control, runner: Runner) -> Result<(), Failed> {
    match control.stop() {
        Ok(()) | Err(ProjectError::RunnerClosed | ProjectError::RunnerLost) => {}
        Err(error) => return Err(error.into()),
    }
    runner.join()?;
    Ok(())
}

pub(super) fn unattended_failure(
    project: &ProjectDir,
    tasks: &[TaskId],
    start: ExitStatus,
) -> Result<ExitStatus, Failed> {
    Ok(TaskEnd::read(project, tasks)?
        .iter()
        .filter(|end| end.account.is_none())
        .filter_map(|end| end.failed)
        .map(FailureKind::exit_status)
        .fold(start, worse))
}

pub(super) fn partial_copies(
    project: &ProjectDir,
    tasks: &[TaskId],
) -> Result<Vec<AccountId>, Failed> {
    let mut accounts: Vec<AccountId> = TaskEnd::read(project, tasks)?
        .into_iter()
        .filter(|end| end.partial)
        .filter_map(|end| end.account)
        .collect();
    accounts.sort_unstable();
    accounts.dedup();
    Ok(accounts)
}

pub(super) fn worse(current: ExitStatus, other: ExitStatus) -> ExitStatus {
    if other.code() > current.code() {
        other
    } else {
        current
    }
}

struct Followed {
    answered: Prompted,
    preflight: ExitStatus,
    checked: bool,
    finished: Vec<TaskId>,
}

impl ProjectCli {
    pub(super) fn print_preflight(&self, since: OffsetDateTime) {
        let mut out = String::new();
        match self.preflight_view() {
            Ok(Some(view)) => {
                render::preflight(&mut out, &view, since);
                print!("{out}");
            }
            Ok(None) | Err(Failed::Shown(_)) => {}
            Err(Failed::Api(error)) => {
                out.push_str(PREFLIGHT_NOT_SHOWN);
                render::error(&mut out, &error);
                eprint!("{out}");
            }
        }
    }

    fn preflight_view(&self) -> Result<Option<Box<StepView>>, Failed> {
        let (session, _) = self.session()?;
        match session.request(Request::Step {
            step: StepId::Preflight,
        }) {
            Response::Step(view) => Ok(Some(view)),
            Response::Error(error) => Err(Failed::Api(*error)),
            _ => Ok(None),
        }
    }
}

fn follow(
    subscription: Subscription,
    control: &Control,
    actor: &Actor,
    terminal: Terminal,
) -> Followed {
    let mut preflight = ExitStatus::Ok;
    let mut checked = false;
    let mut finished = Vec::new();
    let mut out = String::new();
    for event in subscription.events().iter() {
        match &event {
            ApiEvent::Finished { task, .. } => finished.push(*task),
            ApiEvent::PreflightDone { error, .. } => {
                checked = true;
                if let Some(error) = error {
                    preflight = worse(preflight, error.kind.exit_status());
                }
            }
            _ => {}
        }
        render::event(&mut out, &event);
        eprint!("{out}");
        out.clear();
        if let ApiEvent::Prompt { prompt, .. } = &event
            && answer_prompt(prompt, control, actor, terminal) == Prompted::Unanswerable
        {
            eprintln!("{UNANSWERED}");
            return Followed {
                answered: Prompted::Unanswerable,
                preflight,
                checked,
                finished,
            };
        }
    }
    Followed {
        answered: Prompted::Answered,
        preflight,
        checked,
        finished,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Prompted {
    Answered,
    Unanswerable,
}

pub(super) fn requested(
    control: &Control,
    subscription: &Subscription,
    actor: &Actor,
    request: Request,
    terminal: Terminal,
) -> Result<Option<Response>, ProjectError> {
    if Tested::of(&request) != Tested::Step {
        return control.request(actor, request).map(Some);
    }
    let mut asked = Vec::new();
    control.request_watching(actor, request, subscription, &mut |event| match event {
        ApiEvent::Prompt { prompt, .. } if !asked.contains(&prompt.id) => {
            asked.push(prompt.id);
            match answer_prompt(prompt, control, actor, terminal) {
                Prompted::Answered => ControlFlow::Continue(()),
                Prompted::Unanswerable => ControlFlow::Break(()),
            }
        }
        _ => ControlFlow::Continue(()),
    })
}

pub(super) fn answer_prompt(
    prompt: &PromptView,
    control: &Control,
    actor: &Actor,
    terminal: Terminal,
) -> Prompted {
    let mut label = String::new();
    let request = match &prompt.kind {
        PromptKind::DeviceCode {
            url, code, message, ..
        } => {
            match message {
                Some(message) => eprintln!("{message}"),
                None => eprintln!("open {url} and enter the code {code}"),
            }
            return Prompted::Answered;
        }
        PromptKind::Secret { key, label: msg } => {
            msg.append(render::LOCALE, &[], &mut label);
            if terminal == Terminal::Piped {
                eprintln!("{label} ({key}) is needed: {NO_TTY_SECRET}");
                return Prompted::Unanswerable;
            }
            match Secret::prompt(&label) {
                Ok(secret) => Request::ProvideSecret {
                    prompt: prompt.id,
                    key: key.clone(),
                    value: ProvidedSecret::new(secret.into_inner()),
                },
                Err(error) => {
                    eprintln!("{error}");
                    return Prompted::Unanswerable;
                }
            }
        }
        PromptKind::Unlock => {
            if terminal == Terminal::Piped {
                eprintln!("the secret store is locked: {NO_TTY_UNLOCK}");
                return Prompted::Unanswerable;
            }
            match Secret::prompt(PASSPHRASE_PROMPT) {
                Ok(secret) => Request::Unlock {
                    secret: UnlockSecret::Passphrase(ProvidedSecret::new(secret.into_inner())),
                },
                Err(error) => {
                    eprintln!("{error}");
                    return Prompted::Unanswerable;
                }
            }
        }
    };
    if let Ok(Response::Error(error)) = control.request(actor, request) {
        let mut out = String::new();
        render::error(&mut out, &error);
        eprint!("{out}");
    }
    Prompted::Answered
}

pub(super) fn waiting(
    project: &ProjectDir,
    touched: Option<&[AccountId]>,
    leftovers: &[Leftover],
    partial: &[AccountId],
    out: &mut String,
) -> Result<ExitStatus, Failed> {
    let selected = |id: &AccountId| touched.is_none_or(|ids| ids.binary_search(id).is_ok());
    let doc = StatusDoc::read(project)?;
    let start = out.len();
    for account in doc
        .accounts
        .iter()
        .filter(|account| account.waits_for_operator() && selected(&account.id))
    {
        let _ = writeln!(out, "waiting for the operator: {}", account.address);
    }
    for leftover in leftovers
        .iter()
        .filter(|leftover| selected(&leftover.account))
    {
        let noun = if leftover.items == 1 { "item" } else { "items" };
        let _ = writeln!(
            out,
            "{}: {} {noun} {NOT_YET_EXPORTED}",
            leftover.address, leftover.items
        );
    }
    for account in doc.accounts.iter().filter(|account| {
        partial.binary_search(&account.id).is_ok()
            && selected(&account.id)
            && !account.waits_for_operator()
            && leftovers
                .binary_search_by_key(&account.id, |leftover| leftover.account)
                .is_err()
    }) {
        let _ = writeln!(out, "{}: {COPIED_WITH_FAILURES}", account.address);
    }
    Ok(if out.len() == start {
        ExitStatus::Ok
    } else {
        ExitStatus::Partial
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tested {
    Step,
    Saved(Msg),
    Other,
}

impl Tested {
    pub(super) fn of(request: &Request) -> Tested {
        match request {
            Request::Test { .. } => Tested::Step,
            Request::ReloadPlan => Tested::Saved(Msg::UiPlanReloaded),
            Request::Override { .. } => Tested::Saved(Msg::UiSaved),
            _ => Tested::Other,
        }
    }

    pub(super) fn print(self, response: &Response) -> ExitStatus {
        let (Tested::Step, Response::Step(view)) = (self, response) else {
            print_response(response);
            if let (Tested::Saved(msg), Response::Done { .. }) = (self, response) {
                eprintln!("{}", msg.text(Locale::En));
            }
            return ExitStatus::Ok;
        };
        let mut out = String::new();
        let passed = render::test(&mut out, view);
        print!("{out}");
        if passed {
            ExitStatus::Ok
        } else {
            ExitStatus::Usage
        }
    }
}

pub(super) fn print_response(response: &Response) {
    let mut out = String::new();
    match response {
        Response::Step(view) => render::step(&mut out, view),
        Response::Page(page) => json(&mut out, page),
        Response::Log { lines, .. } => json(&mut out, lines),
        Response::Projects(entries) => json(&mut out, entries),
        Response::Inspect(text) => {
            println!("{text}");
            return;
        }
        Response::File(file) => {
            render::warnings(&mut out, &file.warnings);
            eprint!("{out}");
            out.clear();
            let path = absolute(&file.path).map_or(Cow::Borrowed(&*file.path), Cow::Owned);
            out.push_str(&path.to_string_lossy());
            out.push('\n');
        }
        Response::Done { warnings } => {
            render::warnings(&mut out, warnings);
            eprint!("{out}");
            return;
        }
        Response::Accepted { .. } | Response::Error(_) => return,
    }
    print!("{out}");
}

fn json(out: &mut String, value: &impl serde::Serialize) {
    if let Ok(text) = serde_json::to_string(value) {
        out.push_str(&text);
        out.push('\n');
    }
}

impl ProjectCli {
    fn load_plan(&self, path: &Path) -> Result<(), Failed> {
        let text = fs::read_to_string(path).map_err(|source| ProjectError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let plan = Plan::parse(&text)?;
        if !self.project.plan().exists() {
            self.project.create_project(plan.scope)?;
        }
        self.project.edit_draft(|draft| {
            *draft.plan = plan;
            Ok(())
        })?;
        Ok(())
    }

    fn status(&self, json_out: bool) -> Outcome {
        let doc = StatusDoc::read(&self.project)?;
        let mut out = String::new();
        if json_out {
            json(&mut out, &doc);
        } else {
            render::status(&mut out, &doc);
        }
        print!("{out}");
        Ok(ExitStatus::Ok)
    }

    fn audit(&self, format: AuditFormat) -> Outcome {
        let AuditFormat::Jsonl = format;
        let mut out = BufWriter::new(io::stdout().lock());
        let mut line = Vec::new();
        let mut failed = None;
        AuditRecord::each(&self.project, |record| {
            line.clear();
            let written = serde_json::to_writer(&mut line, record)
                .map_err(io::Error::from)
                .and_then(|()| {
                    line.push(b'\n');
                    out.write_all(&line)
                });
            let Err(error) = written else {
                return ControlFlow::Continue(());
            };
            failed = Some(error);
            ControlFlow::Break(())
        })?;
        match failed.map_or_else(|| out.flush(), Err) {
            Ok(()) => Ok(ExitStatus::Ok),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(ExitStatus::Ok),
            Err(error) => {
                eprintln!("audit: {error}");
                Ok(ExitStatus::Archive)
            }
        }
    }

    fn listed(&self, listing: Listing) -> Outcome {
        let project = &self.project;
        let mut out = String::new();
        match listing {
            Listing::Inventory(format) => {
                let page = Page::read_accounts(project, &TableQuery::default())
                    .map_err(|error| Failed::Api(ApiError::from(&error)))?;
                match format {
                    TableFormat::Csv => page.write_csv(&mut out),
                    TableFormat::Json => json(&mut out, &page),
                }
            }
            Listing::Checklist { domain } => {
                let (conn, meta) = StateStore::open_read_only(&project.state())?;
                let (plan, _) = Plan::load(&project.plan(), meta.scope)?;
                let page = domain_checklist(
                    &conn,
                    domain.as_deref(),
                    &TableQuery::default(),
                    OffsetDateTime::now_utc(),
                    plan.cutover.max_delta_age.duration(),
                )
                .map_err(|error| Failed::Api(ApiError::from(&error)))?;
                json(&mut out, &page);
            }
        }
        let mut stdout = io::stdout().lock();
        match stdout
            .write_all(out.as_bytes())
            .and_then(|()| stdout.flush())
        {
            Ok(()) => Ok(ExitStatus::Ok),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(ExitStatus::Ok),
            Err(error) => {
                eprintln!("listing: {error}");
                Ok(ExitStatus::Archive)
            }
        }
    }

    fn wipe(&self) -> Outcome {
        let _lock = ProjectLock::acquire(&self.project)?;
        if Vault::wipe(&self.project.vault())? {
            eprintln!("secret store wiped");
        } else {
            eprintln!("no secret store to wipe");
        }
        Ok(ExitStatus::Ok)
    }

    fn serve(&self) -> Outcome {
        let (plan, _) = self.project.load_plan()?;
        if self.project.finished()? {
            return Err(ProjectError::Finished.into());
        }
        let idle = Duration::from_secs(plan.advanced.runner_idle.secs());
        let unlock = self.prepare(Prompt::Never)?;
        let mut runner = Runner::open(
            self.project.root(),
            RunnerMode::Detached { idle },
            &unlock,
            env_secrets(),
        )?;
        runner.serve_control()?;
        Interrupt::install(Target::Runner(runner.control()));
        runner.join()?;
        Ok(ExitStatus::Ok)
    }

    fn prepare(&self, prompt: Prompt) -> Result<Unlock, Failed> {
        self.project
            .prepare_vault(|vault| self.unlock(vault, prompt))
    }

    fn unlock(&self, vault: VaultFile, prompt: Prompt) -> Result<Unlock, Failed> {
        if let Some(path) = &self.key_file {
            return Ok(Unlock::KeyFile(path.clone()));
        }
        if let Ok(value) = env::var(PASSPHRASE_ENV)
            && !value.is_empty()
        {
            return Ok(Unlock::Passphrase(Zeroizing::new(value)));
        }
        if prompt == Prompt::Never {
            eprintln!(
                "no {PASSPHRASE_PROMPT}: a detached runner needs --key-file or ${PASSPHRASE_ENV}"
            );
            return Err(Failed::Shown(ExitStatus::Usage));
        }
        if !io::stdin().is_terminal() {
            eprintln!(
                "no {PASSPHRASE_PROMPT}: pass --key-file, set ${PASSPHRASE_ENV}, or run on a TTY"
            );
            return Err(Failed::Shown(ExitStatus::Usage));
        }
        let first = prompted(PASSPHRASE_PROMPT)?;
        if vault == VaultFile::Missing && prompted(PASSPHRASE_REPEAT)? != first {
            eprintln!("the passphrases differ; nothing was created");
            return Err(Failed::Shown(ExitStatus::Usage));
        }
        Ok(Unlock::Passphrase(first))
    }

    fn temp_passwords(&self, passphrase_file: Option<&Path>) -> Outcome {
        if self.project.finished()? && !self.project.vault().exists() {
            return Err(ProjectError::Finished.into());
        }
        let mut passphrase = Zeroizing::new(match passphrase_file {
            Some(path) => passphrase_from_file(path)?,
            None => passphrase_from_tty()?,
        });
        long_enough(&passphrase)?;
        let status = self.through_runner(ActionCall::request(Request::Download {
            kind: DownloadKind::TemporaryPasswords,
            base_dn: None,
            temp_passwords: false,
            passphrase: Some(ProvidedSecret::new(mem::take(&mut *passphrase))),
        }))?;
        eprintln!("{EXPORT_OPEN_HINT}");
        Ok(status)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prompt {
    Tty,
    Never,
}

pub(super) fn passphrase_from_file(path: &Path) -> Result<String, Failed> {
    let unreadable = |error: io::Error| {
        eprintln!(
            "cannot read the passphrase file {}: {error}",
            path.display()
        );
        Failed::Shown(ExitStatus::Usage)
    };
    let mut text = Zeroizing::new(String::with_capacity(PASSPHRASE_FILE_MAX + 1));
    fs::File::open(path)
        .and_then(|file| {
            file.take(PASSPHRASE_FILE_MAX as u64 + 1)
                .read_to_string(&mut text)
        })
        .map_err(unreadable)?;
    if text.len() > PASSPHRASE_FILE_MAX {
        eprintln!(
            "the passphrase file {} is longer than {PASSPHRASE_FILE_MAX} bytes",
            path.display()
        );
        return Err(Failed::Shown(ExitStatus::Usage));
    }
    let line = text.trim_end_matches(['\r', '\n']).len();
    text.truncate(line);
    Ok(mem::take(&mut *text))
}

fn long_enough(passphrase: &str) -> Result<(), Failed> {
    if passphrase.chars().count() < EXPORT_PASSPHRASE_MIN_CHARS {
        eprintln!(
            "the {EXPORT_PASSPHRASE_PROMPT} needs at least {EXPORT_PASSPHRASE_MIN_CHARS} characters"
        );
        return Err(Failed::Shown(ExitStatus::Usage));
    }
    Ok(())
}

fn passphrase_from_tty() -> Result<String, Failed> {
    if !io::stdin().is_terminal() {
        eprintln!("no {EXPORT_PASSPHRASE_PROMPT}: pass --passphrase-file or run on a TTY");
        return Err(Failed::Shown(ExitStatus::Usage));
    }
    eprintln!("{EXPORT_PASSPHRASE_ADVICE}");
    let mut first = prompted(EXPORT_PASSPHRASE_PROMPT)?;
    long_enough(&first)?;
    if prompted(EXPORT_PASSPHRASE_REPEAT)? != first {
        eprintln!("the passphrases differ; nothing was written");
        return Err(Failed::Shown(ExitStatus::Usage));
    }
    Ok(mem::take(&mut *first))
}

fn prompted(label: &str) -> Result<Zeroizing<String>, Failed> {
    match Secret::prompt(label) {
        Ok(secret) => Ok(Zeroizing::new(secret.into_inner())),
        Err(error) => {
            eprintln!("{error}");
            Err(Failed::Shown(error.exit_status()))
        }
    }
}

fn env_secrets() -> EnvSecrets {
    Arc::new(|name: &str| env::var(name).ok().map(Zeroizing::new))
}

fn actor() -> Actor {
    let first = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| env::var(name).ok().filter(|value| !value.is_empty()))
    };
    let host = first(&HOST_VARS)
        .or_else(|| {
            fs::read_to_string(HOST_FILE)
                .ok()
                .map(|text| text.trim().to_owned())
        })
        .filter(|host| !host.is_empty());
    Actor::Cli {
        user: first(&USER_VARS)
            .unwrap_or_else(|| UNKNOWN_USER.to_owned())
            .into_boxed_str(),
        host: host
            .unwrap_or_else(|| UNKNOWN_HOST.to_owned())
            .into_boxed_str(),
    }
}
