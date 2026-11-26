/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::app::App;
use crate::error::TuiError;
use crate::exec::Executor;
use crate::msg::{Effect, Effects, Msg};
use crate::term::TerminalGuard;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

const INPUT_POLL: Duration = Duration::from_millis(200);
const INPUT_PANICKED: &str = "the input thread stopped after an internal error";

fn supervise_input(tx: &Sender<Msg>, run: impl FnOnce()) {
    if panic::catch_unwind(AssertUnwindSafe(run)).is_err() {
        let _ = tx.send(Msg::InputFailed(Box::new(io::Error::other(INPUT_PANICKED))));
    }
}

fn input_loop(tx: &Sender<Msg>, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        let event = match event::poll(INPUT_POLL) {
            Ok(false) => continue,
            Ok(true) => event::read(),
            Err(err) => Err(err),
        };
        let msg = match event {
            Ok(Event::Key(key)) if key.kind == KeyEventKind::Release => continue,
            Ok(event @ (Event::Key(_) | Event::Resize(..) | Event::Paste(_))) => Msg::Input(event),
            Ok(_) => continue,
            Err(err) => {
                let _ = tx.send(Msg::InputFailed(Box::new(err)));
                return;
            }
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
}

pub fn run(mut app: App, mut guard: TerminalGuard) -> Result<Option<Box<str>>, TuiError> {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let tx = tx.clone();
        let stop = Arc::clone(&stop);
        thread::Builder::new()
            .name("tui-input".into())
            .spawn(move || supervise_input(&tx, || input_loop(&tx, &stop)))?;
    }
    let mut exec = Executor::new(tx.clone());
    let mut fx = Effects::default();
    app.start(&mut fx, Instant::now());
    let result = execute(&mut exec, &mut app, &tx, &mut fx)
        .and_then(|()| event_loop(&mut exec, &mut app, &rx, &tx, &mut fx, &mut guard));
    stop.store(true, Ordering::SeqCst);
    app.release();
    let restored = guard.restore();
    result?;
    restored?;
    Ok(app.farewell())
}

fn event_loop(
    exec: &mut Executor,
    app: &mut App,
    rx: &Receiver<Msg>,
    tx: &Sender<Msg>,
    fx: &mut Effects,
    guard: &mut TerminalGuard,
) -> Result<(), TuiError> {
    loop {
        if app.dirty {
            guard.terminal().draw(|frame| app.render(frame))?;
            app.dirty = false;
            app.drawn(Instant::now());
        }
        let now = Instant::now();
        let first = match app.next_deadline() {
            None => match rx.recv() {
                Ok(msg) => msg,
                Err(_) => return Ok(()),
            },
            Some(deadline) => match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => Msg::Tick(Instant::now()),
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            },
        };
        dispatch(exec, app, first, tx, fx)?;
        while let Ok(msg) = rx.try_recv() {
            dispatch(exec, app, msg, tx, fx)?;
        }
        if app.quit {
            return Ok(());
        }
    }
}

fn dispatch(
    exec: &mut Executor,
    app: &mut App,
    msg: Msg,
    tx: &Sender<Msg>,
    fx: &mut Effects,
) -> Result<(), TuiError> {
    match msg {
        Msg::InputFailed(err) => return Err(TuiError::Io(*err)),
        Msg::Done(..) | Msg::JobPanicked(_) => exec.finished(&app.slots)?,
        Msg::Input(_)
        | Msg::Tick(_)
        | Msg::Subscribed(..)
        | Msg::Stream(..)
        | Msg::StreamEnded(_) => {}
    }
    app.update(msg, fx, Instant::now());
    execute(exec, app, tx, fx)
}

fn execute(
    exec: &mut Executor,
    app: &mut App,
    tx: &Sender<Msg>,
    fx: &mut Effects,
) -> Result<(), TuiError> {
    for effect in fx.drain() {
        match effect {
            Effect::Spawn(ticket, job) => exec.submit(ticket, job)?,
            Effect::Subscribe(subscribe) => subscribe.spawn(tx.clone())?,
            Effect::Quit => app.quit = true,
        }
    }
    Ok(())
}
