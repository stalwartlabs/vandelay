/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use vandelay_stalwart::provision::desired::DomainName;

use crate::dovecot::OpendkimError;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailcowError {
    #[error("expected one running {service} container on the source host, found {found}")]
    Container { service: &'static str, found: usize },
    #[error("docker ps returned an unexpected container id for {0}")]
    ContainerId(&'static str),
    #[error("the mailcow database returned an unreadable mailbox password row")]
    PasswordRow,
    #[error("the DKIM private key of {0} from the mailcow API is not base64")]
    DkimEncoding(DomainName),
    #[error("the DKIM private key of {domain}: {error}")]
    DkimKey {
        domain: DomainName,
        error: OpendkimError,
    },
}
