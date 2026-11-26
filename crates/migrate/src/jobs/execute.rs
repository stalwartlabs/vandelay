/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use super::TaskOutcome;
use super::archive::archive;
use super::discover::discover;
use super::export::{copy, export};
use super::finish::finish;
use super::flow::flow;
use super::provision::provision;
use super::verify::verify;
use super::{ExportKind, TaskKind};
use crate::preflight;
use crate::runner::JobCtx;
use crate::scheduler::Task;

pub fn execute(task: &Task, ctx: &mut JobCtx) -> TaskOutcome {
    match task.kind {
        TaskKind::Discover => discover(ctx),
        TaskKind::Preflight => preflight::task(task, ctx),
        TaskKind::Provision => provision(ctx),
        TaskKind::Archive => archive(ctx),
        TaskKind::Export { mode } => export(ctx, mode),
        TaskKind::CatchUp => copy(ctx, ExportKind::CreateOnly, TaskKind::CatchUp),
        TaskKind::Switch => flow(ctx, task.kind),
        TaskKind::Finish { steps } => finish(ctx, steps),
        TaskKind::Verify { depth } => verify(ctx, depth, task.kind),
    }
}
