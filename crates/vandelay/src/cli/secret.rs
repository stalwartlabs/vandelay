/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::env;
use std::io::{self, BufRead, IsTerminal, Write};
use std::mem;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use vandelay_engine::error::Error;
use zeroize::Zeroizing;

const INTERRUPT: u8 = 0x03;
const END_OF_INPUT: u8 = 0x04;
const BACKSPACE: u8 = 0x08;
const TAB: u8 = b'\t';
const KILL: u8 = 0x15;
const SPACE: u8 = b' ';
const ERASE: u8 = 0x7f;
const UTF8_CONTINUATION_MASK: u8 = 0xc0;
const UTF8_CONTINUATION: u8 = 0x80;
const SECRET_MAX: usize = 64 * 1024;
const RAW_MODE: &[&str] = &["-echo", "-icanon", "-isig", "min", "1", "time", "0"];
const COOKED_MODE: &[&str] = &["echo", "icanon", "isig"];

static ECHO_OFF: AtomicBool = AtomicBool::new(false);

pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn resolve(flag: Option<&str>, env_var: &str, prompt: &str) -> Result<Secret, Error> {
        if let Some(value) = flag {
            return Ok(Secret(Zeroizing::new(value.to_owned())));
        }
        if let Ok(value) = env::var(env_var)
            && !value.is_empty()
        {
            return Ok(Secret(Zeroizing::new(value)));
        }
        if io::stdin().is_terminal() {
            return Secret::prompt(prompt);
        }
        Err(Error::Usage(format!(
            "no {prompt} provided: pass the flag, set ${env_var}, or run on a TTY for an interactive prompt"
        )))
    }

    pub fn into_inner(mut self) -> String {
        mem::take(&mut *self.0)
    }

    pub fn prompt(label: &str) -> Result<Secret, Error> {
        let mut stderr = io::stderr();
        write!(stderr, "{label}: ")?;
        stderr.flush()?;

        let typed = match EchoGuard::disable() {
            Some(_echo) => Typed::read_raw(io::stdin().lock()),
            None => Typed::read_line(io::stdin().lock()),
        };
        writeln!(stderr)?;
        stderr.flush()?;

        typed?.into_secret(label)
    }
}

#[cfg_attr(all(test, vandelay_tests), derive(Debug, PartialEq, Eq))]
enum Typed {
    Line(Vec<u8>),
    Interrupted,
}

impl Typed {
    fn read_raw(input: impl BufRead) -> io::Result<Typed> {
        let mut line = Zeroizing::new(Vec::with_capacity(SECRET_MAX));
        for byte in input.bytes() {
            match byte? {
                b'\r' | b'\n' => break,
                INTERRUPT => return Ok(Typed::Interrupted),
                END_OF_INPUT if line.is_empty() => break,
                ERASE | BACKSPACE => Typed::erase_char(&mut line),
                KILL => line.clear(),
                byte if byte < SPACE && byte != TAB => {}
                byte if line.len() < SECRET_MAX => line.push(byte),
                _ => {}
            }
        }
        Ok(Typed::Line(mem::take(&mut *line)))
    }

    fn read_line(mut input: impl BufRead) -> io::Result<Typed> {
        let mut line = Zeroizing::new(Vec::new());
        input.read_until(b'\n', &mut line)?;
        while let Some(b'\r' | b'\n') = line.last() {
            line.pop();
        }
        Ok(Typed::Line(mem::take(&mut *line)))
    }

    fn erase_char(line: &mut Vec<u8>) {
        while let Some(byte) = line.pop() {
            if byte & UTF8_CONTINUATION_MASK != UTF8_CONTINUATION {
                break;
            }
        }
    }

    fn into_secret(self, label: &str) -> Result<Secret, Error> {
        let Typed::Line(line) = self else {
            return Err(Error::Cancelled);
        };
        if line.is_empty() {
            return Err(Error::Usage(format!("empty {label}")));
        }
        String::from_utf8(line)
            .map(|text| Secret(Zeroizing::new(text)))
            .map_err(|error| {
                drop(Zeroizing::new(error.into_bytes()));
                Error::Usage(format!("the {label} is not valid UTF-8"))
            })
    }
}

pub(super) struct EchoGuard {
    saved: Box<str>,
}

impl EchoGuard {
    fn disable() -> Option<EchoGuard> {
        let saved = EchoGuard::saved_mode()?;
        let off = EchoGuard::stty(RAW_MODE);
        ECHO_OFF.store(off, Ordering::Relaxed);
        off.then_some(EchoGuard { saved })
    }

    pub(super) fn restore() {
        if ECHO_OFF.swap(false, Ordering::Relaxed) {
            EchoGuard::stty(COOKED_MODE);
        }
    }

    fn stty(args: &[&str]) -> bool {
        Command::new("stty")
            .args(args)
            .stdin(Stdio::inherit())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn saved_mode() -> Option<Box<str>> {
        let out = Command::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())?;
        let saved = str::from_utf8(&out.stdout).ok()?.trim();
        (!saved.is_empty()).then(|| saved.into())
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        ECHO_OFF.store(false, Ordering::Relaxed);
        if !EchoGuard::stty(&[&self.saved]) {
            EchoGuard::stty(COOKED_MODE);
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/secret/tests.rs"]
mod tests;
