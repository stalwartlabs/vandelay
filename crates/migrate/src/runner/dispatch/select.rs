/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Display;

use vandelay_connect::csv::Selection;

use crate::flow::api::{ApiErrorKind, Response};
use crate::flow::id::TableId;
use crate::flow::msg::Msg;
use crate::flow::table::{SelectBy, TableQuery};
use crate::jobs::AccountId;
use crate::scheduler::{Accounts, Command, Initiator, TARGET_COLUMN_IGNORED, match_selection};
use crate::state::page::{self, PageError};

use super::request::Publish;
use super::{Dispatcher, STOPPING};

const UPLOAD: &str = "selection upload";

impl Response {
    fn upload_invalid(text: &dyn Display) -> Response {
        Response::error(
            ApiErrorKind::Invalid,
            Msg::ErrorEngine,
            Some(&format_args!("{UPLOAD}: {text}")),
        )
    }
}

fn account_id(id: u64) -> AccountId {
    AccountId::new(id.cast_signed())
}

impl Dispatcher {
    pub(super) fn select(&mut self, by: Initiator, table: TableId, select: SelectBy) -> Response {
        if table != TableId::Accounts {
            return Response::usage(&format_args!(
                "only the accounts table takes a selection, not the {table} table"
            ));
        }
        if self.status.is_stopping() {
            return Response::refused(&STOPPING);
        }
        let mut target_column = false;
        let (accounts, selected) = match select {
            SelectBy::Ids { ids, selected } => (
                Accounts::from(ids.iter().copied().map(account_id).collect::<Vec<_>>()),
                selected,
            ),
            SelectBy::Filter { filter, selected } => {
                let query = TableQuery {
                    filter: Some(filter),
                    sort: None,
                    page: None,
                };
                match page::accounts(&self.reader, &query) {
                    Ok(page) if page.rows.is_empty() => {
                        let filter = query.filter.as_deref().unwrap_or_default();
                        return Response::refused(&format_args!("no account matches {filter}"));
                    }
                    Ok(page) => (
                        Accounts::Eligible(
                            page.rows.iter().map(|row| account_id(row.id)).collect(),
                        ),
                        selected,
                    ),
                    Err(PageError::State(error)) => return Response::project_error(&error),
                    Err(error @ (PageError::Filter(_) | PageError::Sort { .. })) => {
                        return Response::usage(&error);
                    }
                }
            }
            SelectBy::All => (Accounts::All, true),
            SelectBy::None => (Accounts::All, false),
            SelectBy::Csv(body) => {
                let file = match Selection::read(body.as_bytes()) {
                    Ok(file) => file,
                    Err(error) => return Response::upload_invalid(&error),
                };
                if file.rows.is_empty() {
                    return Response::upload_invalid(&"names no account");
                }
                match match_selection(&self.reader, &file) {
                    Ok(Ok(matched)) => {
                        target_column = file.target_column;
                        (
                            Accounts::from(
                                matched.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
                            ),
                            true,
                        )
                    }
                    Ok(Err(text)) => return Response::upload_invalid(&text),
                    Err(error) => return Response::project_error(&error),
                }
            }
        };
        let warning = target_column.then_some(TARGET_COLUMN_IGNORED);
        self.apply_selection(by, Command::Select { accounts, selected }, warning)
    }

    pub(super) fn deselect(&mut self, by: Initiator) -> Response {
        if self.status.is_stopping() {
            return Response::refused(&STOPPING);
        }
        let deselect = Command::Deselect {
            accounts: Accounts::All,
        };
        self.apply_selection(by, deselect, None)
    }

    fn apply_selection(
        &mut self,
        by: Initiator,
        command: Command,
        warning: Option<&'static str>,
    ) -> Response {
        let admission = self.plan.admission(&self.dir);
        let applied = match self.scheduler.action(command, by, None, admission) {
            Ok(applied) => applied,
            Err(error) => return Response::from(error),
        };
        if let Some(warning) = warning {
            self.warning(warning.into());
        }
        match self.publish_applied(&applied, Publish::PerAccount) {
            Ok(()) => Response::Accepted {
                tasks: applied.tasks,
                accounts: applied.accounts,
            },
            Err(error) => Response::project_error(&error),
        }
    }
}
