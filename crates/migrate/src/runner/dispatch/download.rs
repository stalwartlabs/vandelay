/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::flow::api::{Actor, Response, Secret};
use crate::flow::id::{DownloadKind, ReportFormat};
use crate::report::files::{Files, Held, Secrets};

use super::Dispatcher;

impl Dispatcher {
    fn files<'a>(&'a self, actor: &'a Actor) -> Files<'a> {
        Files {
            reader: &self.reader,
            dir: &self.dir,
            plan: &self.plan.resolved,
            secrets: Secrets::Open(Held {
                vault: &self.vault,
                state: &self.state,
                actor,
            }),
        }
    }

    pub(super) fn report(&self, actor: &Actor, format: ReportFormat) -> Response {
        self.files(actor).report(format)
    }

    pub(super) fn download(
        &self,
        actor: &Actor,
        kind: DownloadKind,
        base_dn: Option<&str>,
        temp_passwords: bool,
        passphrase: Option<&Secret>,
    ) -> Response {
        self.files(actor)
            .download(kind, base_dn, temp_passwords, passphrase)
    }
}
