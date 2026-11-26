/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[cfg(unix)]
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io;
use std::iter;
use std::mem;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_stalwart::provision::desired::DomainName;
use zeroize::Zeroizing;

use crate::error::ConnectError;
use crate::plan::resolve;

mod control;
mod process;

use control::{control_dir, control_path, quoted_option};
use process::{execute, read_capped};

pub const MAX_OUTPUT: u64 = 64 << 20;
const OUTPUT_LIMIT: usize = MAX_OUTPUT as usize + 1;
const MAX_STDERR: usize = 4 << 10;
const READ_START: usize = 8 << 10;
const TIMEOUT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);
const SSH: &str = "ssh";
const CAT: &str = "cat";
const LS: &str = "ls";
const ROOT: &str = "/";
const EMPTY_INIT: &str = "/dev/null";
const STAT_FORMAT: &str = "%u %a";
const ZMPROV: &str = "/opt/zimbra/bin/zmprov";
const ZMPROV_LDAP: &str = "-l";
const ZMPROV_ACCOUNTS: &str = "getAllAccounts";
const ZMPROV_VERBOSE: &str = "-v";
const ZMPROV_NO_DEFAULTS: &str = "-e";
const ZMPROV_DOMAIN: &str = "getDomain";
#[cfg(unix)]
const MODE_BITS: u32 = 0o7777;
const GRACE: Duration = Duration::from_secs(2);
const FILE_ERROR: i32 = 1;
const NO_SUCH_FILE: &str = ": No such file or directory";
const LOCALE_MESSAGES: &str = "LC_MESSAGES";
const C_LOCALE: &str = "C";
const REMOTE_LOCALE: &str = "env LC_MESSAGES=C ";
const SSH_OPTIONS: &[&str] = &[
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "ServerAliveInterval=10",
    "-o",
    "ServerAliveCountMax=3",
];
const NO_MULTIPLEX: &[&str] = &["-o", "ControlMaster=no", "-o", "ControlPath=none"];
const MULTIPLEX: &[&str] = &["-o", "ControlMaster=auto", "-o", "ControlPersist=60"];
const CONTROL_PATH: &str = "ControlPath";
const KNOWN_HOSTS: &str = "UserKnownHostsFile";
#[cfg(unix)]
const CONTROL_BASE: &str = "/tmp";
#[cfg(unix)]
const FALLBACK_ATTEMPTS: usize = 8;
#[cfg(unix)]
const CONTROL_DIR: &str = "vd-ssh-";
#[cfg(unix)]
const CONTROL_MODE: u32 = 0o700;
#[cfg(unix)]
const PERMISSION_BITS: u32 = 0o777;
#[cfg(unix)]
const STICKY_BIT: u32 = 0o1000;
#[cfg(unix)]
const SHARED_WRITE_BITS: u32 = 0o022;
#[cfg(unix)]
const ROOT_UID: u32 = 0;
const CONTROL_NAME: usize = 16;
const MAX_CONTROL_PATH: usize = 86;
const ABSENT: u64 = u64::MAX;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum HostAccess {
    Local {
        root: PathBuf,
    },
    Ssh {
        destination: Box<str>,
        identity: Option<PathBuf>,
        known_hosts: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlEngine {
    Mysql,
    Postgres,
    Sqlite,
}

#[derive(Debug, Clone, Copy)]
pub enum ZmprovQuery<'a> {
    Accounts(&'a DomainName),
    Domain {
        domain: &'a DomainName,
        attrs: &'a [&'a str],
    },
}

#[derive(Debug, Clone, Copy)]
pub enum HostCommand<'a> {
    ReadFile(&'a Path),
    ListDir(&'a Path),
    Stat(&'a [&'a Path]),
    Realpath(&'a Path),
    Doveconf(&'a [&'a str]),
    Docker(&'a [&'a str]),
    Zmprov(ZmprovQuery<'a>),
    Sql {
        engine: SqlEngine,
        database: &'a str,
        query: &'a str,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("{0:?} is outside the host access root")]
    OutsideRoot(PathBuf),
    #[error(
        "{program} cannot run against the mounted root {root:?}; use ssh host access or root \"/\""
    )]
    LocalCommand {
        program: &'static str,
        root: PathBuf,
    },
    #[error("database name {0:?} must not start with '-'")]
    Database(Box<str>),
    #[error("argument {0:?} must not start with '-'")]
    Argument(Box<str>),
    #[error("{0:?} is not a UTF-8 path")]
    NonUtf8Path(PathBuf),
    #[error("{path}: {error}")]
    Read { path: PathBuf, error: io::Error },
    #[error("cannot start {program}: {error}")]
    Spawn {
        program: &'static str,
        error: io::Error,
    },
    #[error("file owners and modes cannot be read on this platform")]
    NoOwnership,
    #[error("{program} produced more than {MAX_OUTPUT} bytes")]
    TooLarge { program: &'static str },
    #[error("{program} did not finish within {} seconds", TIMEOUT.as_secs())]
    Timeout { program: &'static str },
    #[error("{program} was interrupted")]
    Cancelled { program: &'static str },
    #[error("{program} exited but a process it started kept its output open")]
    Unfinished { program: &'static str },
    #[error("{program} failed ({status}): {stderr}")]
    Failed {
        program: &'static str,
        status: ExitStatus,
        stderr: Box<str>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Absence {
    Missing,
    Unreadable,
}

impl Absence {
    pub(crate) fn of(stderr: &str) -> Absence {
        match stderr
            .lines()
            .map(str::trim_end)
            .rfind(|line| !line.is_empty())
        {
            Some(line) if line.ends_with(NO_SUCH_FILE) => Absence::Missing,
            _ => Absence::Unreadable,
        }
    }
}

impl HostError {
    pub fn absence(&self) -> Option<Absence> {
        match self {
            HostError::Read { error, .. } => match error.kind() {
                io::ErrorKind::NotFound => Some(Absence::Missing),
                io::ErrorKind::PermissionDenied => Some(Absence::Unreadable),
                _ => None,
            },
            HostError::Failed {
                program,
                status,
                stderr,
            } if status.code() == Some(FILE_ERROR)
                && hashify::set!(program.as_bytes(), "cat", "realpath") =>
            {
                Some(Absence::of(stderr))
            }
            _ => None,
        }
    }

    pub(crate) fn into_absence(self) -> Result<Absence, ConnectError> {
        self.absence().ok_or_else(|| self.into())
    }

    fn utf8(path: &Path) -> Result<&str, HostError> {
        path.to_str()
            .ok_or_else(|| HostError::NonUtf8Path(path.to_path_buf()))
    }
}

impl HostCommand<'_> {
    fn program(&self) -> &'static str {
        match self {
            HostCommand::ReadFile(_) => CAT,
            HostCommand::ListDir(_) => LS,
            HostCommand::Stat(_) => "stat",
            HostCommand::Realpath(_) => "realpath",
            HostCommand::Doveconf(_) => "doveconf",
            HostCommand::Docker(_) => "docker",
            HostCommand::Zmprov(_) => ZMPROV,
            HostCommand::Sql {
                engine: SqlEngine::Mysql,
                ..
            } => "mysql",
            HostCommand::Sql {
                engine: SqlEngine::Postgres,
                ..
            } => "psql",
            HostCommand::Sql {
                engine: SqlEngine::Sqlite,
                ..
            } => "sqlite3",
        }
    }

    pub fn argv(&self) -> Result<SmallVec<[&str; 8]>, HostError> {
        let mut argv = SmallVec::new();
        argv.push(self.program());
        match self {
            HostCommand::ReadFile(path) | HostCommand::Realpath(path) => {
                argv.extend(["--", HostError::utf8(path)?]);
            }
            HostCommand::ListDir(path) => {
                argv.extend(["-1A", "--", HostError::utf8(path)?]);
            }
            HostCommand::Stat(paths) => {
                argv.extend(["-L", "-c", STAT_FORMAT, "--"]);
                for path in *paths {
                    argv.push(HostError::utf8(path)?);
                }
            }
            HostCommand::Doveconf(args) | HostCommand::Docker(args) => argv.extend_from_slice(args),
            HostCommand::Zmprov(query) => {
                argv.push(ZMPROV_LDAP);
                let (domain, attrs) = match query {
                    ZmprovQuery::Accounts(domain) => {
                        argv.extend([ZMPROV_ACCOUNTS, ZMPROV_VERBOSE, ZMPROV_NO_DEFAULTS]);
                        (domain, &[][..])
                    }
                    ZmprovQuery::Domain { domain, attrs } => {
                        argv.push(ZMPROV_DOMAIN);
                        (domain, *attrs)
                    }
                };
                for arg in iter::once(domain.as_str()).chain(attrs.iter().copied()) {
                    if arg.starts_with('-') {
                        return Err(HostError::Argument(arg.into()));
                    }
                    argv.push(arg);
                }
            }
            HostCommand::Sql {
                engine,
                database,
                query,
            } => {
                if database.starts_with('-') {
                    return Err(HostError::Database((*database).into()));
                }
                match engine {
                    SqlEngine::Mysql => argv.extend(["-N", "-B", "-e", query, "--", database]),
                    SqlEngine::Postgres => argv.extend(["-X", "-At", "-c", query, "--", database]),
                    SqlEngine::Sqlite => argv.extend([
                        "-readonly",
                        "-batch",
                        "-noheader",
                        "-init",
                        EMPTY_INIT,
                        database,
                        query,
                    ]),
                }
            }
        }
        Ok(argv)
    }
}

impl HostAccess {
    pub fn resolve_paths(&mut self, project_root: &Path) {
        match self {
            HostAccess::Local { root } => resolve(project_root, root),
            HostAccess::Ssh {
                identity,
                known_hosts,
                ..
            } => {
                for path in identity.iter_mut().chain(known_hosts.iter_mut()) {
                    resolve(project_root, path);
                }
            }
        }
    }

    pub(crate) fn read_file(
        &self,
        path: &Path,
        cancel: &Cancel,
    ) -> Result<Zeroizing<Vec<u8>>, ConnectError> {
        Ok(Zeroizing::new(
            self.run(&HostCommand::ReadFile(path), cancel)?,
        ))
    }

    pub(crate) fn read_key(
        &self,
        path: &Path,
        cancel: &Cancel,
    ) -> Result<Result<Zeroizing<Vec<u8>>, Absence>, ConnectError> {
        match self.run(&HostCommand::ReadFile(path), cancel) {
            Ok(bytes) => Ok(Ok(Zeroizing::new(bytes))),
            Err(error) => error.into_absence().map(Err),
        }
    }

    pub fn run(&self, command: &HostCommand<'_>, cancel: &Cancel) -> Result<Vec<u8>, HostError> {
        match (self, command) {
            (HostAccess::Local { root }, HostCommand::ReadFile(path)) => {
                LocalRoot::new(root).read(path)
            }
            (HostAccess::Local { root }, HostCommand::ListDir(path)) => {
                LocalRoot::new(root).list(path)
            }
            (HostAccess::Local { root }, HostCommand::Stat(paths)) => {
                LocalRoot::new(root).stat(paths)
            }
            (HostAccess::Local { root }, HostCommand::Realpath(path)) => {
                LocalRoot::new(root).realpath(path)
            }
            (HostAccess::Local { root }, _) if root != Path::new(ROOT) => {
                Err(HostError::LocalCommand {
                    program: command.program(),
                    root: root.clone(),
                })
            }
            (HostAccess::Local { .. }, _) => {
                let argv = command.argv()?;
                let mut process = Command::new(command.program());
                process.args(argv.get(1..).unwrap_or_default());
                execute(process, command.program(), cancel)
            }
            (HostAccess::Ssh { .. }, _) => execute(
                self.ssh(&command.argv()?, control_dir().as_deref()),
                command.program(),
                cancel,
            ),
        }
    }

    fn ssh(&self, argv: &[&str], control: Option<&Path>) -> Command {
        let mut process = Command::new(SSH);
        process.args(SSH_OPTIONS);
        if let HostAccess::Ssh {
            destination,
            identity,
            known_hosts,
        } = self
        {
            match control.and_then(|dir| {
                control_path(
                    dir,
                    destination,
                    identity.as_deref(),
                    known_hosts.as_deref(),
                )
            }) {
                Some(path) => {
                    process
                        .args(MULTIPLEX)
                        .arg("-o")
                        .arg(quoted_option(CONTROL_PATH, &path));
                }
                None => {
                    process.args(NO_MULTIPLEX);
                }
            }
            if let Some(identity) = identity {
                process
                    .arg("-i")
                    .arg(identity)
                    .args(["-o", "IdentitiesOnly=yes"]);
            }
            if let Some(known_hosts) = known_hosts {
                process
                    .arg("-o")
                    .arg(quoted_option(KNOWN_HOSTS, known_hosts))
                    .args(["-o", "StrictHostKeyChecking=yes"]);
            }
            process.args(["--", destination]).arg(remote_command(argv));
        }
        process
    }
}

pub fn remote_command(argv: &[&str]) -> String {
    let mut out = String::with_capacity(
        REMOTE_LOCALE.len() + argv.iter().map(|a| a.len() + 3).sum::<usize>(),
    );
    out.push_str(REMOTE_LOCALE);
    for (index, arg) in argv.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push('\'');
        for part in arg.split_inclusive('\'') {
            match part.strip_suffix('\'') {
                Some(head) => {
                    out.push_str(head);
                    out.push_str("'\\''");
                }
                None => out.push_str(part),
            }
        }
        out.push('\'');
    }
    out
}

struct LocalRoot<'a> {
    root: &'a Path,
    canonical: Option<PathBuf>,
}

impl<'a> LocalRoot<'a> {
    fn new(root: &'a Path) -> LocalRoot<'a> {
        LocalRoot {
            root,
            canonical: None,
        }
    }

    fn canonical(&mut self, reported: &Path) -> Result<&Path, HostError> {
        let canonical = match self.canonical.take() {
            Some(canonical) => canonical,
            None => self.root.canonicalize().map_err(|error| HostError::Read {
                path: reported.to_path_buf(),
                error,
            })?,
        };
        Ok(self.canonical.insert(canonical))
    }

    fn path(&mut self, path: &Path) -> Result<PathBuf, HostError> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        let outside = || HostError::OutsideRoot(path.to_path_buf());
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(outside());
        }
        let joined = self.root.join(relative);
        let full = joined.canonicalize().map_err(|error| HostError::Read {
            path: joined.clone(),
            error,
        })?;
        if !full.starts_with(self.canonical(&joined)?) {
            return Err(outside());
        }
        Ok(full)
    }

    fn list(&mut self, path: &Path) -> Result<Vec<u8>, HostError> {
        let full = self.path(path)?;
        let error = |error| HostError::Read {
            path: full.clone(),
            error,
        };
        let mut names = Vec::new();
        for entry in fs::read_dir(&full).map_err(error)? {
            let entry = entry.map_err(error)?;
            names.extend_from_slice(entry.file_name().as_encoded_bytes());
            names.push(b'\n');
            if names.len() as u64 > MAX_OUTPUT {
                return Err(HostError::TooLarge { program: LS });
            }
        }
        Ok(names)
    }

    fn realpath(&mut self, path: &Path) -> Result<Vec<u8>, HostError> {
        let full = self.path(path)?;
        let relative = full
            .strip_prefix(self.canonical(self.root)?)
            .map_err(|_| HostError::OutsideRoot(path.to_path_buf()))?;
        let resolved = Path::new(ROOT).join(relative);
        let mut out = resolved.into_os_string().into_encoded_bytes();
        out.push(b'\n');
        Ok(out)
    }

    #[cfg(unix)]
    fn stat(&mut self, paths: &[&Path]) -> Result<Vec<u8>, HostError> {
        let mut out = String::with_capacity(paths.len() * 12);
        for path in paths {
            let full = self.path(path)?;
            let metadata = fs::metadata(&full).map_err(|error| HostError::Read {
                path: full.clone(),
                error,
            })?;
            let _ = writeln!(out, "{} {:o}", metadata.uid(), metadata.mode() & MODE_BITS);
        }
        Ok(out.into_bytes())
    }

    #[cfg(not(unix))]
    fn stat(&mut self, _paths: &[&Path]) -> Result<Vec<u8>, HostError> {
        Err(HostError::NoOwnership)
    }

    fn read(&mut self, path: &Path) -> Result<Vec<u8>, HostError> {
        let full = self.path(path)?;
        let error = |error| HostError::Read {
            path: full.clone(),
            error,
        };
        let mut file = File::open(&full).map_err(error)?;
        let size = file.metadata().map_err(error)?.len().min(MAX_OUTPUT);
        let mut bytes = Zeroizing::new(Vec::new());
        read_capped(
            &mut file,
            &mut bytes,
            usize::try_from(size).unwrap_or_default().saturating_add(1),
            OUTPUT_LIMIT,
        )
        .map_err(error)?;
        if bytes.len() as u64 > MAX_OUTPUT {
            return Err(HostError::TooLarge { program: CAT });
        }
        Ok(mem::take(&mut *bytes))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/connect/src/host/tests.rs"]
mod tests;
