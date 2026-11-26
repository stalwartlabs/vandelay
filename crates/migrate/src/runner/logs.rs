/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::flow::ops::log::LogRecord;
#[cfg(unix)]
use crate::project::atomic::PRIVATE_MODE;
use crate::project::create_private_dir;

pub const RUNNER_LOG: &str = "runner";
pub const LOG_SUFFIX: &str = ".log";
pub const ROTATE_AT: u64 = 10 * 1024 * 1024;
pub const ROTATED: u32 = 4;
const OPEN_MAX: usize = 64;

#[derive(Debug)]
struct LogFile {
    file: File,
    len: u64,
    limit: u64,
}

impl LogFile {
    fn open(dir: &Path, path: &Path) -> io::Result<LogFile> {
        let file = match options().open(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                create_private_dir(dir).map_err(io::Error::other)?;
                options().open(path)?
            }
            opened => opened?,
        };
        let len = file.metadata()?.len();
        Ok(LogFile {
            file,
            len,
            limit: ROTATE_AT,
        })
    }

    fn full(&self, adding: u64) -> bool {
        self.len > 0 && self.len.saturating_add(adding) > self.limit
    }

    fn write(&mut self, line: &[u8]) -> io::Result<()> {
        self.file.write_all(line)?;
        self.len = self.len.saturating_add(line.len() as u64);
        Ok(())
    }
}

#[derive(Debug)]
pub struct LogFiles {
    dir: PathBuf,
    open: HashMap<Box<str>, LogFile>,
    failing: HashSet<Box<str>>,
    line: Vec<u8>,
}

impl LogFiles {
    pub fn new(dir: PathBuf) -> LogFiles {
        LogFiles {
            dir,
            open: HashMap::new(),
            failing: HashSet::new(),
            line: Vec::new(),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        let mut file = OsString::with_capacity(name.len() + LOG_SUFFIX.len());
        file.push(name);
        file.push(LOG_SUFFIX);
        self.dir.join(file)
    }

    pub fn write(&mut self, name: &str, record: &LogRecord) -> Option<Box<str>> {
        match self.append(name, record) {
            Ok(()) => {
                if !self.failing.is_empty() {
                    self.failing.remove(name);
                }
                None
            }
            Err(error) => self.failing.insert(name.into()).then(|| {
                format!(
                    "{}: log lines are not written or the file is not rotated: {error}",
                    self.path(name).display()
                )
                .into_boxed_str()
            }),
        }
    }

    fn append(&mut self, name: &str, record: &LogRecord) -> io::Result<()> {
        self.line.clear();
        serde_json::to_writer(&mut self.line, record).map_err(io::Error::other)?;
        self.line.push(b'\n');
        let adding = self.line.len() as u64;
        if let Some(log) = self.open.get_mut(name) {
            if !log.full(adding) {
                let written = log.write(&self.line);
                if written.is_err() {
                    self.open.remove(name);
                }
                return written;
            }
            self.open.remove(name);
        }
        let path = self.path(name);
        let mut log = LogFile::open(&self.dir, &path)?;
        let mut rotated = Ok(());
        if log.full(adding) {
            drop(log);
            rotated = rotate(&path);
            log = LogFile::open(&self.dir, &path)?;
            if rotated.is_err() {
                log.limit = log.len.saturating_add(ROTATE_AT);
            }
        }
        log.write(&self.line)?;
        if self.open.len() >= OPEN_MAX {
            self.open.clear();
        }
        self.open.insert(name.into(), log);
        rotated
    }
}

pub fn generation(path: &Path, n: u32) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

fn rotate(path: &Path) -> io::Result<()> {
    for n in (1..ROTATED).rev() {
        rename_if_present(&generation(path, n), &generation(path, n + 1))?;
    }
    rename_if_present(path, &generation(path, 1))
}

fn rename_if_present(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(PRIVATE_MODE);
    }
    options
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/runner/logs/tests.rs"]
mod tests;
