/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
#[cfg(unix)]
use std::io;
use std::process;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

#[cfg(unix)]
use signal_hook::consts::SIGTERM;
#[cfg(unix)]
use signal_hook::iterator::Signals;
use vandelay_engine::error::ExitStatus;
use vandelay_engine::logging::Logger;
use vandelay_engine::sync::RunOptions;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_migrate::control::Control;

use super::secret::EchoGuard;

#[cfg(unix)]
const SIGTERM_THREAD: &str = "sigterm";

const ENGINE_STAGES: &[Stage] = &[Stage::Drain, Stage::Abort];
const RUNNER_STAGES: &[Stage] = &[Stage::Drain];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Drain,
    Abort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Notice(Stage),
    Exit,
}

pub enum Target {
    Engine { cancel: Cancel, logger: Logger },
    Runner(Control),
    Detach(Arc<Mutex<Box<str>>>),
}

impl Press {
    pub fn nth(stages: &[Stage], count: u8) -> Press {
        stages
            .get(usize::from(count))
            .map_or(Press::Exit, |&stage| Press::Notice(stage))
    }
}

impl Target {
    pub fn engine(options: &RunOptions) -> Target {
        Target::Engine {
            cancel: options.cancel.clone(),
            logger: options.logger.clone(),
        }
    }

    const fn stages(&self) -> &'static [Stage] {
        match self {
            Target::Engine { .. } => ENGINE_STAGES,
            Target::Runner(_) | Target::Detach(_) => RUNNER_STAGES,
        }
    }
}

pub struct Interrupt {
    presses: AtomicU8,
    stages: &'static [Stage],
    notices: Sender<Stage>,
}

struct Notifier {
    target: Target,
}

impl Interrupt {
    pub fn install(target: Target) {
        let (notices, pending) = channel();
        let interrupt = Arc::new(Interrupt {
            presses: AtomicU8::new(0),
            stages: target.stages(),
            notices,
        });
        let notifier = Notifier { target };
        let on_press = Arc::clone(&interrupt);
        if let Err(err) = ctrlc::set_handler(move || on_press.press()) {
            notifier.warn(format_args!("Ctrl-C handler not installed: {err}"));
        }
        #[cfg(unix)]
        if let Err(err) = interrupt.on_terminate() {
            notifier.warn(format_args!("SIGTERM handler not installed: {err}"));
        }
        thread::spawn(move || notifier.run(&pending));
    }

    fn press(&self) {
        let count = self.presses.fetch_add(1, Ordering::Relaxed);
        match Press::nth(self.stages, count) {
            Press::Exit => {
                EchoGuard::restore();
                process::exit(ExitStatus::Interrupted.code())
            }
            Press::Notice(stage) => {
                let _ = self.notices.send(stage);
            }
        }
    }

    #[cfg(unix)]
    fn on_terminate(self: Arc<Interrupt>) -> io::Result<()> {
        let mut signals = Signals::new([SIGTERM])?;
        thread::Builder::new()
            .name(SIGTERM_THREAD.into())
            .spawn(move || signals.forever().for_each(|_| self.press()))?;
        Ok(())
    }
}

impl Notifier {
    fn run(&self, pending: &Receiver<Stage>) {
        for stage in pending {
            self.apply(stage);
        }
    }

    fn warn(&self, text: fmt::Arguments<'_>) {
        match &self.target {
            Target::Engine { logger, .. } => logger.warn(text),
            Target::Runner(_) | Target::Detach(_) => eprintln!("warning: {text}"),
        }
    }

    fn apply(&self, stage: Stage) {
        match (&self.target, stage) {
            (Target::Engine { cancel, logger }, Stage::Drain) => {
                logger.notice(format_args!(
                    "interrupt: finishing in-flight work; press Ctrl-C again to discard uncommitted work"
                ));
                cancel.drain();
            }
            (Target::Engine { cancel, logger }, Stage::Abort) => {
                logger.notice(format_args!(
                    "interrupt: stopping and discarding uncommitted work; press Ctrl-C again to exit immediately"
                ));
                cancel.abort();
            }
            (Target::Runner(control), _) => {
                eprintln!(
                    "stopping: running tasks finish their current step; press Ctrl-C again to exit immediately"
                );
                let _ = control.stop();
            }
            (Target::Detach(holder), _) => {
                eprintln!("{}", holder.lock().unwrap_or_else(PoisonError::into_inner));
                EchoGuard::restore();
                process::exit(ExitStatus::Interrupted.code())
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/interrupt/tests.rs"]
mod tests;
