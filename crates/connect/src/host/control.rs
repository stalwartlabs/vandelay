/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[cfg(unix)]
use std::fmt::Write as _;
#[cfg(unix)]
use std::fs::{self, DirBuilder};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use blake3::Hasher;
#[cfg(unix)]
use rustix::process::geteuid;

use super::{ABSENT, CONTROL_NAME, MAX_CONTROL_PATH};
#[cfg(unix)]
use super::{
    CONTROL_BASE, CONTROL_DIR, CONTROL_MODE, FALLBACK_ATTEMPTS, PERMISSION_BITS, ROOT_UID,
    SHARED_WRITE_BITS, STICKY_BIT,
};

pub(super) fn quoted_option(name: &str, path: &Path) -> String {
    let path = path.to_string_lossy();
    let mut option = String::with_capacity(name.len() + path.len() + 8);
    option.push_str(name);
    option.push_str("=\"");
    for part in path.split_inclusive('%') {
        option.push_str(part);
        if part.ends_with('%') {
            option.push('%');
        }
    }
    option.push('"');
    option
}

#[cfg(unix)]
pub(super) fn control_dir() -> Option<PathBuf> {
    control_dir_in(Path::new(CONTROL_BASE))
}

#[cfg(not(unix))]
pub(super) fn control_dir() -> Option<PathBuf> {
    None
}

#[cfg(unix)]
pub(super) fn control_dir_in(base: &Path) -> Option<PathBuf> {
    if !base.is_absolute() {
        return None;
    }
    let euid = geteuid().as_raw();
    let base_holds = fs::metadata(base).is_ok_and(|metadata| {
        metadata.is_dir()
            && (metadata.uid() == ROOT_UID || metadata.uid() == euid)
            && (metadata.mode() & STICKY_BIT != 0 || metadata.mode() & SHARED_WRITE_BITS == 0)
    });
    if !base_holds {
        return None;
    }
    let mut name = String::with_capacity(CONTROL_DIR.len() + 10);
    let _ = write!(name, "{CONTROL_DIR}{euid}");
    let dir = base.join(&name);
    match DirBuilder::new().mode(CONTROL_MODE).create(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    if is_private_dir(&dir, euid) {
        return Some(dir);
    }
    name.push('-');
    fallback_control_dir(base, &name, euid)
}

#[cfg(unix)]
fn fallback_control_dir(base: &Path, prefix: &str, euid: u32) -> Option<PathBuf> {
    let mut found: Option<PathBuf> = None;
    for entry in fs::read_dir(base).ok()?.flatten() {
        let file_name = entry.file_name();
        let generated = file_name
            .as_encoded_bytes()
            .strip_prefix(prefix.as_bytes())
            .is_some_and(|suffix| {
                suffix.len() == CONTROL_NAME
                    && suffix
                        .iter()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            });
        if !generated {
            continue;
        }
        let path = entry.path();
        if is_private_dir(&path, euid) && found.as_ref().is_none_or(|first| path < *first) {
            found = Some(path);
        }
    }
    if found.is_some() {
        return found;
    }
    let mut seed = Hasher::new();
    seed.update(&process::id().to_le_bytes());
    if let Ok(elapsed) = SystemTime::now().duration_since(UNIX_EPOCH) {
        seed.update(&elapsed.as_nanos().to_le_bytes());
    }
    let mut stream = seed.finalize_xof();
    let mut name = String::with_capacity(prefix.len() + CONTROL_NAME);
    for _ in 0..FALLBACK_ATTEMPTS {
        let mut suffix = [0u8; CONTROL_NAME / 2];
        stream.fill(&mut suffix);
        name.clear();
        name.push_str(prefix);
        for byte in suffix {
            let _ = write!(name, "{byte:02x}");
        }
        let dir = base.join(&name);
        match DirBuilder::new().mode(CONTROL_MODE).create(&dir) {
            Ok(()) if is_private_dir(&dir, euid) => return Some(dir),
            Ok(()) => {
                let _ = fs::remove_dir(&dir);
                return None;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

#[cfg(unix)]
fn is_private_dir(path: &Path, euid: u32) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_dir()
            && metadata.uid() == euid
            && metadata.mode() & PERMISSION_BITS == CONTROL_MODE
    })
}

pub(super) fn control_path(
    dir: &Path,
    destination: &str,
    identity: Option<&Path>,
    known_hosts: Option<&Path>,
) -> Option<PathBuf> {
    let mut hasher = Hasher::new();
    for part in [
        Some(destination.as_bytes()),
        identity.map(|path| path.as_os_str().as_encoded_bytes()),
        known_hosts.map(|path| path.as_os_str().as_encoded_bytes()),
    ] {
        match part {
            Some(bytes) => {
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
            None => {
                hasher.update(&ABSENT.to_le_bytes());
            }
        }
    }
    let hex = hasher.finalize().to_hex();
    let path = dir.join(hex.get(..CONTROL_NAME)?);
    let text = path.to_str()?;
    (text.len() <= MAX_CONTROL_PATH && !text.contains('"')).then_some(path)
}
