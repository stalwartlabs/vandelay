/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::logging::Logger;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    Mbox,
    Ics,
    Vcf,
}

impl FileKind {
    fn of(path: &Path) -> Option<FileKind> {
        let ext = path.extension()?.to_str()?;
        hashify::map_ignore_case!(ext.as_bytes(), FileKind,
            "mbox" => FileKind::Mbox,
            "ics" => FileKind::Ics,
            "vcf" => FileKind::Vcf,
        )
        .copied()
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    pub path: PathBuf,
    pub kind: FileKind,
}

#[derive(Debug, Default)]
pub struct WalkResult {
    pub files: Vec<DiscoveredFile>,
    pub symlink_cycles: u64,
    pub io_failures: u64,
}

impl WalkResult {
    pub fn by_kind(&self, kind: FileKind) -> impl Iterator<Item = &DiscoveredFile> {
        self.files.iter().filter(move |f| f.kind == kind)
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn scan(root: &Path, logger: &Logger) -> io::Result<WalkResult> {
        let mut walker = Walker {
            result: WalkResult::default(),
            visited: HashSet::new(),
            logger,
        };
        walker.walk_dir(root)?;
        let mut result = walker.result;
        result.files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(result)
    }
}

struct Walker<'a> {
    result: WalkResult,
    visited: HashSet<PathBuf>,
    logger: &'a Logger,
}

impl Walker<'_> {
    fn walk_dir(&mut self, dir: &Path) -> io::Result<()> {
        let logger = self.logger;
        let canonical = fs::canonicalize(dir)?;
        if !self.visited.insert(canonical) {
            self.result.symlink_cycles += 1;
            logger.warn(format_args!(
                "symlink cycle at {}; not followed again",
                dir.display()
            ));
            return Ok(());
        }

        let entries = match fs::read_dir(dir) {
            Ok(it) => it,
            Err(e) => {
                self.result.io_failures += 1;
                logger.warn(format_args!("cannot read directory {}: {e}", dir.display()));
                return Ok(());
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    self.result.io_failures += 1;
                    logger.warn(format_args!(
                        "cannot read an entry of {}: {e}",
                        dir.display()
                    ));
                    continue;
                }
            };
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(t) => t,
                Err(e) => {
                    self.result.io_failures += 1;
                    logger.warn(format_args!(
                        "cannot read the file type of {}: {e}",
                        path.display()
                    ));
                    continue;
                }
            };
            if file_type.is_dir() {
                self.walk_dir(&path)?;
                continue;
            }
            if file_type.is_symlink() {
                let target_meta = match fs::metadata(&path) {
                    Ok(m) => m,
                    Err(e) => {
                        self.result.io_failures += 1;
                        logger.warn(format_args!(
                            "cannot resolve symlink {}: {e}",
                            path.display()
                        ));
                        continue;
                    }
                };
                if target_meta.is_dir() {
                    self.walk_dir(&path)?;
                    continue;
                }
                if !target_meta.is_file() {
                    continue;
                }
            } else if !file_type.is_file() {
                continue;
            }
            if let Some(kind) = FileKind::of(&path) {
                self.result.files.push(DiscoveredFile { path, kind });
            }
        }
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/takeout/walk/tests.rs"]
mod tests;
