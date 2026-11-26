/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailuError {
    #[error(
        "the Radicale URL {0} is plain http; set cleartext = \"allow\" for a Radicale reached only inside the Docker network"
    )]
    Cleartext(Box<str>),
    #[error("expected one running Mailu webdav (Radicale) container on the source host, found {0}")]
    Container(usize),
    #[error("docker ps returned an unexpected container id for the Mailu webdav service")]
    ContainerId,
    #[error(
        "the Radicale URL host {host} is not an address of the webdav container whose collections were listed (it has {addresses}); set radicale to that container's address on the mailu_radicale network"
    )]
    Foreign { host: Box<str>, addresses: Box<str> },
}
