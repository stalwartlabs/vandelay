/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io::{self, Read};
use std::mem;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Instant;

use vandelay_engine::sync::cancel::{Cancel, CancelLevel};
use zeroize::Zeroizing;

use super::{
    C_LOCALE, GRACE, HostError, LOCALE_MESSAGES, MAX_OUTPUT, MAX_STDERR, OUTPUT_LIMIT, POLL,
    READ_START, TIMEOUT,
};

pub(super) fn read_capped(
    reader: &mut dyn Read,
    out: &mut Zeroizing<Vec<u8>>,
    hint: usize,
    limit: usize,
) -> io::Result<()> {
    let first = hint.max(READ_START);
    let mut filled = out.len();
    let result = loop {
        if filled == out.len() {
            if filled >= limit {
                break Ok(());
            }
            let capacity = filled.saturating_mul(2).max(first).min(limit);
            let mut grown = Zeroizing::new(Vec::with_capacity(capacity));
            grown.extend_from_slice(out);
            grown.resize(capacity, 0);
            *out = grown;
        }
        let Some(spare) = out.get_mut(filled..) else {
            break Ok(());
        };
        match reader.read(spare) {
            Ok(0) => break Ok(()),
            Ok(read) => filled = filled.saturating_add(read).min(out.len()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => break Err(error),
        }
    };
    out.truncate(filled);
    result
}

pub(super) fn execute(
    mut process: Command,
    program: &'static str,
    cancel: &Cancel,
) -> Result<Vec<u8>, HostError> {
    let mut child = process
        .env(LOCALE_MESSAGES, C_LOCALE)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| HostError::Spawn { program, error })?;
    let stdout = drain(child.stdout.take(), OUTPUT_LIMIT);
    let stderr = drain(child.stderr.take(), MAX_STDERR);
    let (status, early) = wait(&mut child, program, cancel, &stdout);
    let status = status?;
    let mut stdout = match early {
        Some(bytes) => bytes,
        None => {
            collect(&stdout, Instant::now() + GRACE).ok_or(HostError::Unfinished { program })?
        }
    };
    if stdout.len() as u64 > MAX_OUTPUT {
        return Err(HostError::TooLarge { program });
    }
    if !status.success() {
        let stderr = collect(&stderr, Instant::now() + GRACE).unwrap_or_default();
        return Err(HostError::Failed {
            program,
            status,
            stderr: String::from_utf8_lossy(&stderr).trim().into(),
        });
    }
    Ok(mem::take(&mut *stdout))
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>, limit: usize) -> Receiver<Zeroizing<Vec<u8>>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut bytes = Zeroizing::new(Vec::new());
        let Some(mut pipe) = pipe else {
            let _ = sender.send(bytes);
            return;
        };
        let _ = read_capped(&mut pipe, &mut bytes, 0, limit);
        let capped = bytes.len() >= limit;
        let _ = sender.send(bytes);
        if !capped {
            return;
        }
        let mut discard = Zeroizing::new([0u8; READ_START]);
        loop {
            match pipe.read(discard.as_mut_slice()) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    receiver
}

fn collect(
    receiver: &Receiver<Zeroizing<Vec<u8>>>,
    deadline: Instant,
) -> Option<Zeroizing<Vec<u8>>> {
    receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
}

fn wait(
    child: &mut Child,
    program: &'static str,
    cancel: &Cancel,
    stdout: &Receiver<Zeroizing<Vec<u8>>>,
) -> (Result<ExitStatus, HostError>, Option<Zeroizing<Vec<u8>>>) {
    let deadline = Instant::now() + TIMEOUT;
    let mut early = None;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return (Ok(status), early);
        }
        if early.is_none() {
            early = stdout.try_recv().ok();
        }
        let stop = if early
            .as_ref()
            .is_some_and(|bytes| bytes.len() as u64 > MAX_OUTPUT)
        {
            Some(HostError::TooLarge { program })
        } else if cancel.level() == CancelLevel::Abort {
            Some(HostError::Cancelled { program })
        } else if Instant::now() >= deadline {
            Some(HostError::Timeout { program })
        } else {
            None
        };
        if let Some(error) = stop {
            let _ = child.kill();
            let _ = child.wait();
            return (Err(error), early);
        }
        thread::sleep(POLL);
    }
}
