/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::Connection;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::flow::api::ApiError;
use crate::flow::error::FlowError;
use crate::flow::fields::{FieldId, StepDraft};
use crate::flow::id::{ActionId, StepId};
use crate::flow::msg::{Arg, Msg};
use crate::flow::value::{FieldEdit, Kind, Value};
use crate::flow::view::{ActionView, Block, Level, StepView};
use crate::plan::{Plan, Scope, Selection};
use crate::project::ProjectError;
use crate::scheduler::{Discovery, ProjectRun, UntickCounts, discovered};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tick {
    #[default]
    Plain,
    Shown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Untick {
    pub(crate) movable: u32,
}

impl FieldEdit {
    pub fn posted_select_all(edits: &[FieldEdit]) -> Option<bool> {
        edits
            .iter()
            .rev()
            .find(|edit| edit.field == FieldId::SelectionAll)
            .and_then(|edit| Kind::Bool.accept(edit.value.clone()).ok())
            .and_then(|value| value.to_bool().ok())
    }
}

impl Untick {
    pub(crate) fn clears(self, after: &Plan) -> Option<Untick> {
        let selection = &after.selection;
        (!selection.all && selection.csv.is_none()).then_some(self)
    }
}

impl Plan {
    pub(super) fn discover_action(&self, pending: bool) -> ActionView {
        ActionView::new(ActionId::Discover, self.sides_ready() && !pending)
    }

    pub(super) fn sides_ready(&self) -> bool {
        self.target().is_ok() && self.source().is_ok()
    }

    pub fn keep_source_system(
        &self,
        conn: &Connection,
        edits: &[FieldEdit],
    ) -> Result<(), ApiError> {
        let mut posted = edits
            .iter()
            .filter(|edit| edit.field == FieldId::SourceSystem)
            .peekable();
        if posted.peek().is_none() {
            return Ok(());
        }
        let Some(saved) = StepDraft::from_plan(StepId::SourceAccess, self)
            .map(|draft| draft.get(FieldId::SourceSystem))
            .filter(|saved| *saved != Value::Absent)
        else {
            return Ok(());
        };
        let kind = FieldId::SourceSystem.spec().kind;
        let changes = posted
            .filter_map(|edit| kind.accept(edit.value.clone()).ok())
            .any(|value| value != saved);
        if changes && discovered(conn).map_err(|error| ApiError::from(&error))? {
            return Err(ApiError::from(&FlowError::SourceSystemFixed));
        }
        Ok(())
    }

    fn ruled(&self) -> bool {
        self.scope == Scope::Server && self.selection.all && self.selection.csv.is_none()
    }

    fn select_all_shown(&self, discovery: &Discovery) -> bool {
        self.scope == Scope::Server
            && self.selection.csv.is_none()
            && !self.selection.all
            && discovery.ticks_all(&self.selection)
    }

    pub(crate) fn untick(
        &self,
        conn: &Connection,
        discovery: Option<&Discovery>,
        seen: Tick,
        edits: &mut Vec<FieldEdit>,
    ) -> Result<Option<Untick>, ProjectError> {
        let Some(discovery) = discovery else {
            return Ok(None);
        };
        if self.scope != Scope::Server || self.selection.csv.is_some() {
            return Ok(None);
        }
        let shown = seen == Tick::Shown || self.select_all_shown(discovery);
        match FieldEdit::posted_select_all(edits) {
            Some(true) if shown && !self.selection.all => {
                edits.retain(|edit| edit.field != FieldId::SelectionAll);
                Ok(None)
            }
            Some(false) if shown || self.selection.all => {
                let movable = UntickCounts::read(conn)?.movable;
                Ok((movable > 0).then_some(Untick { movable }))
            }
            _ => Ok(None),
        }
    }
}

impl Discovery {
    fn ticks_all(&self, selection: &Selection) -> bool {
        matches!(
            self,
            Discovery::Done { selected, unselected, .. }
                if *selected > 0 && unselected.eligible(selection) == 0
        )
    }

    pub(crate) fn read_for(
        conn: &Connection,
        step: StepId,
        now: OffsetDateTime,
    ) -> Result<Option<Discovery>, ProjectError> {
        match step {
            StepId::Accounts | StepId::Account => Discovery::read(conn, now).map(Some),
            _ => Ok(None),
        }
    }
}

impl StepView {
    pub fn untick_asks(&self, edits: &[FieldEdit]) -> Option<u64> {
        if FieldEdit::posted_select_all(edits) != Some(false) {
            return None;
        }
        self.blocks.iter().find_map(|block| match block {
            Block::Notice {
                msg: Msg::NoticeSelectAllShown | Msg::NoticeSelectAllUntick,
                args,
                ..
            } => match args.first() {
                Some(Arg::Count(movable)) if *movable > 0 => Some(*movable),
                _ => None,
            },
            _ => None,
        })
    }

    pub fn untick_staying(&self) -> Option<u64> {
        self.blocks.iter().find_map(|block| match block {
            Block::Notice {
                msg: Msg::NoticeSelectAllShown | Msg::NoticeSelectAllUntick,
                args,
                ..
            } => match args.get(1) {
                Some(Arg::Count(staying)) if *staying > 0 => Some(*staying),
                _ => None,
            },
            _ => None,
        })
    }

    pub fn fix_source_system(&mut self, conn: &Connection) -> Result<(), ProjectError> {
        if !matches!(self.step, StepId::SourceDetect | StepId::SourceAccess) || !discovered(conn)? {
            return Ok(());
        }
        let mut shown = false;
        self.blocks
            .iter_mut()
            .filter_map(|block| match block {
                Block::Fields { fields, .. } => Some(fields),
                _ => None,
            })
            .flatten()
            .filter(|field| field.id == FieldId::SourceSystem)
            .for_each(|field| {
                field.enabled = false;
                shown = true;
            });
        if shown {
            self.blocks.insert(
                0,
                Block::notice(Level::Info, Msg::IssueSourceSystemFixed, Box::default()),
            );
        }
        Ok(())
    }

    pub fn add_discovery(
        &mut self,
        conn: &Connection,
        plan: &Plan,
        now: OffsetDateTime,
    ) -> Result<Option<Tick>, ProjectError> {
        self.fix_source_system(conn)?;
        let Some(discovery) = Discovery::read_for(conn, self.step, now)? else {
            return Ok(None);
        };
        let counts = match plan.ruled() || plan.select_all_shown(&discovery) {
            true => UntickCounts::read(conn)?,
            false => UntickCounts::default(),
        };
        Ok(Some(self.insert_discovery(plan, discovery, counts)))
    }

    pub fn insert_discovery(
        &mut self,
        plan: &Plan,
        discovery: Discovery,
        counts: UntickCounts,
    ) -> Tick {
        let action = plan.discover_action(discovery == Discovery::Pending);
        let shown = plan.select_all_shown(&discovery);
        let ruled = plan.ruled();
        let untick = ((shown || ruled) && counts != UntickCounts::default()).then(|| {
            Block::notice(
                Level::Info,
                match shown {
                    true => Msg::NoticeSelectAllShown,
                    false => Msg::NoticeSelectAllUntick,
                },
                Box::new([
                    Arg::Count(u64::from(counts.movable)),
                    Arg::Count(u64::from(counts.staying)),
                ]),
            )
        });
        let mut left_out = None;
        let (level, msg, args): (Level, Msg, Box<[Arg]>) = match discovery {
            Discovery::Never => (Level::Info, Msg::DiscoveryNever, Box::default()),
            Discovery::Pending => (Level::Info, Msg::DiscoveryPending, Box::default()),
            Discovery::Done {
                at,
                accounts,
                unselected,
                ..
            } => {
                let left = unselected.left_out(&plan.selection);
                if ruled && left > 0 {
                    left_out = Some(Block::notice(
                        Level::Warn,
                        Msg::NoticeSelectAllLeftOut,
                        Box::new([
                            Arg::Count(u64::from(accounts.saturating_sub(left))),
                            Arg::Count(u64::from(accounts)),
                            Arg::Count(u64::from(left)),
                        ]),
                    ));
                }
                (
                    Level::Info,
                    if accounts == 1 {
                        Msg::DiscoveryDoneOne
                    } else {
                        Msg::DiscoveryDone
                    },
                    Box::new([Arg::Count(u64::from(accounts)), stamp(at)]),
                )
            }
            Discovery::Failed { at, error } => (
                Level::Warn,
                Msg::DiscoveryFailed,
                Box::new([stamp(at), Arg::Text(error)]),
            ),
        };
        if shown {
            self.blocks
                .iter_mut()
                .filter_map(|block| match block {
                    Block::Fields { fields, .. } => Some(fields),
                    _ => None,
                })
                .flatten()
                .filter(|field| field.id == FieldId::SelectionAll)
                .for_each(|field| field.value = Value::Bool(true));
        }
        self.blocks.splice(
            0..0,
            [
                Some(Block::notice(level, msg, args)),
                left_out,
                Some(Block::Actions {
                    actions: vec![action],
                }),
                untick,
            ]
            .into_iter()
            .flatten(),
        );
        match shown {
            true => Tick::Shown,
            false => Tick::Plain,
        }
    }
}

impl ProjectRun {
    pub(super) fn notice(self, action: ActionId) -> Option<Block> {
        let label = Arg::Msg(action.label());
        let (level, msg, args): (Level, Msg, Box<[Arg]>) = match self {
            ProjectRun::Never => return None,
            ProjectRun::Pending => (Level::Info, Msg::ProjectRunPending, Box::new([label])),
            ProjectRun::Ended { at, failed: None } => (
                Level::Info,
                Msg::ProjectRunDone,
                Box::new([label, stamp(at)]),
            ),
            ProjectRun::Ended {
                at,
                failed: Some(error),
            } => (
                Level::Warn,
                Msg::ProjectRunFailed,
                Box::new([label, stamp(at), Arg::Text(error)]),
            ),
        };
        Some(Block::notice(level, msg, args))
    }
}

pub(super) fn stamp(at: i64) -> Arg {
    Arg::Text(
        OffsetDateTime::from_unix_timestamp(at)
            .ok()
            .and_then(|at| at.format(&Rfc3339).ok())
            .unwrap_or_else(|| at.to_string())
            .into_boxed_str(),
    )
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/discovery/tests.rs"]
mod tests;
