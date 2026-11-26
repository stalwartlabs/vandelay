/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use super::ProjectError;

const TEMP_SUFFIX: &str = ".tmp";
#[cfg(unix)]
pub(crate) const PRIVATE_MODE: u32 = 0o600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Shared,
    Private,
}

pub fn write_atomic(path: &Path, contents: &[u8], access: Access) -> Result<(), ProjectError> {
    Staged::write(path, contents, access)?.install()
}

#[derive(Debug)]
pub struct Staged {
    temp: PathBuf,
    path: PathBuf,
    installed: bool,
}

impl Staged {
    pub fn write(path: &Path, contents: &[u8], access: Access) -> Result<Staged, ProjectError> {
        let temp = temp_path(path)?;
        remove_if_present(&temp)?;
        let staged = Staged {
            path: path.to_path_buf(),
            installed: false,
            temp,
        };
        let mut file = open_new(&staged.temp, access).map_err(ProjectError::io(&staged.temp))?;
        file.write_all(contents)
            .and_then(|()| file.sync_all())
            .map_err(ProjectError::io(&staged.temp))?;
        drop(file);
        Ok(staged)
    }

    pub fn install(mut self) -> Result<(), ProjectError> {
        fs::rename(&self.temp, &self.path).map_err(ProjectError::io(&self.path))?;
        self.installed = true;
        sync_parent(&self.path)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.installed {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

pub fn write_new(path: &Path, contents: &[u8], access: Access) -> Result<(), ProjectError> {
    let mut file = open_new(path, access).map_err(|source| match source.kind() {
        ErrorKind::AlreadyExists => ProjectError::Exists {
            path: path.to_path_buf(),
        },
        _ => ProjectError::Io {
            path: path.to_path_buf(),
            source,
        },
    })?;
    if let Err(source) = file.write_all(contents).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(ProjectError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    drop(file);
    sync_parent(path)
}

pub fn remove_if_present(path: &Path) -> Result<(), ProjectError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(ProjectError::Io {
            path: path.to_path_buf(),
            source: error,
        }),
        _ => Ok(()),
    }
}

pub(crate) fn temp_path(path: &Path) -> Result<PathBuf, ProjectError> {
    let name = path.file_name().ok_or_else(|| ProjectError::Io {
        path: path.to_path_buf(),
        source: ErrorKind::InvalidInput.into(),
    })?;
    let mut temp = OsString::with_capacity(name.len() + TEMP_SUFFIX.len() + 1);
    temp.push(".");
    temp.push(name);
    temp.push(TEMP_SUFFIX);
    Ok(path.with_file_name(temp))
}

fn open_new(path: &Path, access: Access) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if access == Access::Private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(PRIVATE_MODE);
    }
    #[cfg(not(unix))]
    let _ = access;
    options.open(path)
}

#[cfg(unix)]
pub(crate) fn sync_parent(path: &Path) -> Result<(), ProjectError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(ProjectError::io(parent))
}

#[cfg(not(unix))]
pub(crate) fn sync_parent(_path: &Path) -> Result<(), ProjectError> {
    Ok(())
}
