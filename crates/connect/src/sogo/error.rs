/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SogoError {
    #[error(
        "SOGo refused the sign-in of the superuser {user} ({reason}); it is not retried, because SOGo locks a mailbox out after repeated failures; check its password and SOGoSuperUsernames, or remove sogo from the plan"
    )]
    Refused { user: Box<str>, reason: Box<str> },
    #[error("SOGo answered an unreadable privilege listing: {0}")]
    Answer(Box<str>),
}
