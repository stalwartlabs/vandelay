/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use crate::archive::{LocalId, SourceId};
use crate::error::Error;
use crate::imap::automap::FolderRole;
use crate::imap::error::ImapError;
use crate::import::Selection;
use crate::sync::PlanCounts;
use crate::sync::diff::IdDiff;
use crate::types::ObjectType;

use super::folders::{FolderFilters, ResolvedFolder};
use super::gmail::Enumeration;
use super::run::ImapRun;

impl ImapRun {
    pub(super) fn dry_run(
        &mut self,
        source: Option<SourceId>,
        folders: &[ResolvedFolder],
        enumeration: Enumeration,
        filters: &FolderFilters,
        listed: &HashSet<String>,
        claimed: &[&'static str],
    ) -> Result<(), Error> {
        let selection = filters.selection();
        let logger = &self.run.options().logger.clone();
        let store = self.run.store();
        let ids = source.map(|sid| store.imap_ids(sid));
        let state = source.map(|sid| store.imap_folder_state(sid));
        let failed = &mut self.counts.email.failed;
        let mut mailbox = PlanCounts::default();
        let mut email = PlanCounts::default();

        let local_mailboxes = match ids {
            Some(ids) => ids.folders()?,
            None => HashMap::new(),
        };
        let server: HashSet<&str> = folders.iter().map(|f| f.name.as_str()).collect();
        let mut vanished: Vec<&str> = Vec::new();
        for (name, id) in &local_mailboxes {
            if server.contains(name.as_str()) {
                continue;
            }
            if selection == Selection::Narrowed
                && (listed.contains(name)
                    || !filters.selects_archived(name, store.mailboxes().facts(*id)?.as_ref()))
            {
                continue;
            }
            vanished.push(name);
        }
        let mailboxes = store.mailboxes();
        let mut released = Vec::new();
        for folder in folders {
            if let Some(&id) = local_mailboxes.get(&folder.name) {
                released.extend(FolderRole::released_role(
                    folder.role,
                    &mailboxes,
                    id,
                    claimed,
                )?);
            }
        }
        let mut named_roles = Vec::new();
        for folder in folders {
            if local_mailboxes.contains_key(&folder.name) {
                mailbox.present += 1;
            } else if enumeration.archives_mailbox(folder) {
                mailbox.new += 1;
                if let Some(role) = folder.role.and_then(FolderRole::name_role)
                    && (released.iter().any(|r| r == role)
                        || mailboxes.unique_role(Some(role), None)?.is_some())
                {
                    named_roles.push((Box::from(folder.name.as_str()), role));
                }
            }
        }
        mailbox.vanished = vanished.len() as u64;

        for folder in folders.iter().filter(|f| enumeration.includes(f)) {
            let selected = match self.control.select(folder) {
                Ok(selected) => selected,
                Err(e) => {
                    logger.note(format_args!(
                        "cannot select folder \"{}\": {e}",
                        folder.name
                    ));
                    *failed += 1;
                    continue;
                }
            };
            let server_uidvalidity = selected.uidvalidity;
            let mut count = selected.count;
            let server_uids = match self.control.uids(&mut count) {
                Ok(uids) => match count.short_of(uids.len()) {
                    Some(short) => {
                        logger.note(format_args!(
                            "folder \"{}\" cannot be checked: {short}",
                            folder.name
                        ));
                        *failed += 1;
                        continue;
                    }
                    None => uids,
                },
                Err(ImapError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(e) => {
                    logger.note(format_args!(
                        "cannot list the UIDs of folder \"{}\": {e}",
                        folder.name
                    ));
                    *failed += 1;
                    continue;
                }
            };
            let prev = match state {
                Some(state) => state.get(&folder.name)?,
                None => None,
            };
            let changed = prev
                .as_ref()
                .filter(|p| p.uidvalidity != server_uidvalidity && server_uidvalidity != 0);
            let local: HashMap<u32, LocalId> = match ids {
                Some(ids) if changed.is_none() => ids
                    .items_in(&folder.name)?
                    .into_iter()
                    .filter(|((v, _), _)| server_uidvalidity == 0 || *v == server_uidvalidity)
                    .map(|((_, uid), id)| (uid, id))
                    .collect(),
                _ => HashMap::new(),
            };
            let plan = IdDiff::compute(server_uids, &local).plan();
            email.new += plan.new;
            email.vanished += plan.vanished;
            email.present += plan.present;
            if let Some(prev) = changed {
                logger.progress(format_args!(
                    "UIDVALIDITY of folder \"{}\" changed from {} to {server_uidvalidity}; every message counts as new",
                    folder.name, prev.uidvalidity
                ));
            }
        }
        if let Some(ids) = ids {
            for name in &vanished {
                email.vanished += ids.items_in(name)?.len() as u64;
            }
            for name in ids.folders_with_items()? {
                if !local_mailboxes.contains_key(&name) && !server.contains(name.as_str()) {
                    email.vanished += ids.items_in(&name)?.len() as u64;
                }
            }
        }
        let summary = self.run.summary();
        *summary.plan(ObjectType::Mailbox) = mailbox;
        *summary.plan(ObjectType::Email) = email;
        summary.named_roles.extend(named_roles);

        self.control.logout();
        Ok(())
    }
}
