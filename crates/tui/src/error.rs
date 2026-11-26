/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io;

use vandelay_engine::error::ExitStatus;

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error("the interactive console needs a terminal on stdin and stdout")]
    NotInteractive,
    #[error("terminal error: {0}")]
    Io(#[from] io::Error),
}

impl TuiError {
    pub fn exit_status(&self) -> ExitStatus {
        match self {
            TuiError::NotInteractive => ExitStatus::Usage,
            TuiError::Io(_) => ExitStatus::Archive,
        }
    }
}
