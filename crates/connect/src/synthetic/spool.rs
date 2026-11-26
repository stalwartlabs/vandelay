/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;

use super::Plan;
use super::directory::Account;
use super::mail::Mail;
use crate::error::ConnectError;

pub const MAILDIR: &str = "maildir";
pub const DAV: &str = "dav";
const STAMP: &str = "stamp";
const STAGING: &str = ".staging";
const RETIRED: &str = ".retired";
const FAULTS: &str = ".faults";
const FLAKY: &str = ".flaky";
const MAILDIR_DIRS: [&str; 3] = ["cur", "new", "tmp"];
const CUR: &str = "cur";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Generated {
    pub bytes: u64,
    pub messages: u64,
    pub groupware: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Written(Generated),
    Reused(Generated),
}

impl Outcome {
    pub const fn generated(self) -> Generated {
        match self {
            Outcome::Written(generated) | Outcome::Reused(generated) => generated,
        }
    }
}

pub struct Spool<'a> {
    pub root: &'a Path,
    pub fingerprint: &'a str,
}

#[derive(Default)]
pub struct Buffers {
    name: String,
    path: PathBuf,
    message: Vec<u8>,
    scratch: Vec<u8>,
}

impl Spool<'_> {
    pub fn account_dir(&self, account: &Account) -> PathBuf {
        self.root.join(account.address.as_str())
    }

    pub fn ensure(
        &self,
        plan: &Plan,
        account: &Account,
        buffers: &mut Buffers,
    ) -> Result<Outcome, ConnectError> {
        let dir = self.account_dir(account);
        if let Some(generated) = self.stamped(&dir) {
            return Ok(Outcome::Reused(generated));
        }
        let staging = self.staged(STAGING, account);
        if staging.exists() {
            fs::remove_dir_all(&staging).map_err(|error| ConnectError::io(&staging, &error))?;
        }
        let generated = self.write(plan, account, &staging, buffers);
        let generated = match generated {
            Ok(generated) => generated,
            Err(error) => {
                let _ = fs::remove_dir_all(&staging);
                return Err(error);
            }
        };
        self.install(&dir, &staging, account)?;
        Ok(Outcome::Written(generated))
    }

    fn write(
        &self,
        plan: &Plan,
        account: &Account,
        staging: &Path,
        buffers: &mut Buffers,
    ) -> Result<Generated, ConnectError> {
        let mail = Mail::new(plan, account);
        let maildir = staging.join(MAILDIR);
        for folder in &mail.folders {
            for sub in MAILDIR_DIRS {
                let path = maildir.join(&**folder).join(sub);
                fs::create_dir_all(&path).map_err(|error| ConnectError::io(&path, &error))?;
            }
        }
        let mut generated = Generated::default();
        for message in mail.messages(plan, account) {
            let Some(folder) = mail.folders.get(message.folder) else {
                continue;
            };
            message.file_name(account, &mut buffers.name);
            message.render(plan, account, &mut buffers.scratch, &mut buffers.message);
            buffers.path.clear();
            buffers.path.push(&maildir);
            buffers.path.push(&**folder);
            buffers.path.push(CUR);
            buffers.path.push(&buffers.name);
            write_file(&buffers.path, &buffers.message)?;
            generated.bytes += buffers.message.len() as u64;
            generated.messages += 1;
        }
        if account.has_groupware(plan) {
            let (items, bytes) = account.write_groupware(plan, &staging.join(DAV), buffers)?;
            generated.groupware = items;
            generated.bytes += bytes;
        }
        let mut stamp = String::with_capacity(self.fingerprint.len() + 48);
        let _ = write!(
            stamp,
            "{}\n{} {} {}\n",
            self.fingerprint, generated.bytes, generated.messages, generated.groupware
        );
        write_file(&staging.join(STAMP), stamp.as_bytes())?;
        Ok(generated)
    }

    fn install(&self, dir: &Path, staging: &Path, account: &Account) -> Result<(), ConnectError> {
        let retired = match dir.exists() {
            true => {
                let retired = self.staged(RETIRED, account);
                create_dir(&self.root.join(RETIRED))?;
                fs::rename(dir, &retired).map_err(|error| ConnectError::io(dir, &error))?;
                Some(retired)
            }
            false => None,
        };
        let installed = fs::rename(staging, dir);
        if let Some(retired) = &retired {
            let _ = fs::remove_dir_all(retired);
        }
        match installed {
            Ok(()) => Ok(()),
            Err(_) if self.stamped(dir).is_some() => {
                let _ = fs::remove_dir_all(staging);
                Ok(())
            }
            Err(error) => Err(ConnectError::io(dir, &error)),
        }
    }

    fn staged(&self, area: &str, account: &Account) -> PathBuf {
        let mut name = String::with_capacity(account.address.as_str().len() + 24);
        let _ = write!(
            name,
            "{}.{}.{:?}",
            account.address,
            process::id(),
            thread::current().id()
        );
        self.root.join(area).join(name)
    }

    fn stamped(&self, dir: &Path) -> Option<Generated> {
        let text = fs::read_to_string(dir.join(STAMP)).ok()?;
        let (fingerprint, counts) = text.split_once('\n')?;
        if fingerprint != self.fingerprint {
            return None;
        }
        let mut counts = counts.split_ascii_whitespace().map(str::parse::<u64>);
        Some(Generated {
            bytes: counts.next()?.ok()?,
            messages: counts.next()?.ok()?,
            groupware: counts.next()?.ok()?,
        })
    }

    pub fn first_failure(&self, account: &Account, epoch: u32) -> Result<bool, ConnectError> {
        let dir = self.root.join(FAULTS);
        fs::create_dir_all(&dir).map_err(|error| ConnectError::io(&dir, &error))?;
        let mut name = String::with_capacity(account.address.as_str().len() + FLAKY.len() + 11);
        let _ = write!(name, "{}.{epoch}{FLAKY}", account.address);
        let marker = dir.join(name);
        match File::create_new(&marker) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(ConnectError::io(&marker, &error)),
        }
    }
}

impl Buffers {
    pub fn parts(&mut self) -> (&mut String, &mut PathBuf, &mut Vec<u8>) {
        (&mut self.name, &mut self.path, &mut self.message)
    }
}

pub fn write_file(path: &Path, bytes: &[u8]) -> Result<(), ConnectError> {
    File::create(path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|error| ConnectError::io(path, &error))
}

pub fn create_dir(path: &Path) -> Result<(), ConnectError> {
    fs::create_dir_all(path).map_err(|error| ConnectError::io(path, &error))
}
