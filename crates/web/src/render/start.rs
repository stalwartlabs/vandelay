/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::Path;

use axum::response::Html;
use maud::{Markup, html};
use vandelay_migrate::flow::api::{ApiError, ProjectEntry};
use vandelay_migrate::flow::fields::FieldId;
use vandelay_migrate::flow::msg::{Arg, Msg};
use vandelay_migrate::flow::value::Kind;

use crate::guard::CSRF_FIELD;

use super::icon::Icon;
use super::{Ctx, layout};

pub struct Start<'a> {
    pub root: Option<&'a Path>,
    pub projects: &'a [ProjectEntry],
    pub error: Option<&'a ApiError>,
}

pub fn page(ctx: &Ctx<'_>, start: &Start<'_>) -> Html<String> {
    let title = ctx.text(Msg::UiProjects);
    let main = html! {
        div class="page-head" {
            div class="page-title" {
                span class="page-icon" { (Icon::FolderOpen) }
                h1 { (title) }
            }
        }
        @if let Some(error) = start.error {
            p class="notice error" role="alert" {
                (Icon::CircleAlert)
                span { (ctx.msg(error.msg, &error.args)) }
            }
        }
        div class="tile-grid" {
            section class="tile" aria-labelledby="projects-title" {
                h2 id="projects-title" { (Icon::Folder) (ctx.text(Msg::UiExistingProjects)) }
                @if start.projects.is_empty() {
                    p { (ctx.text(Msg::UiNoProjects)) }
                } @else {
                    ul class="project-list" {
                        @for entry in start.projects {
                            (project(ctx, entry))
                        }
                    }
                }
            }
            @if let Some(root) = start.root {
                (create(ctx, root))
            }
        }
    };
    layout::page(ctx, title, main)
}

fn project(ctx: &Ctx<'_>, entry: &ProjectEntry) -> Markup {
    let name = entry.dir.file_name().map_or_else(
        || entry.dir.to_string_lossy(),
        |name| name.to_string_lossy(),
    );
    let action = format!("/projects/{}/open", entry.id);
    html! {
        li {
            div {
                strong { (name) }
                div class="meta" {
                    (ctx.text(entry.scope.label())) " · " (ctx.text(entry.step.title()))
                    @if entry.finished.is_some() {
                        " · " span class="badge" { (ctx.text(Msg::UiProjectFinished)) }
                    }
                    @if let Some(state) = entry.runner {
                        " · " span class="badge" { (ctx.msg(Msg::UiRunnerState, &[Arg::Msg(state.label())])) }
                    }
                }
                @if let Some(error) = &entry.error {
                    div class="issue" { (ctx.msg(error.msg, &error.args)) }
                }
            }
            form class="inline-form" method="post" action=(action) {
                input type="hidden" name=(CSRF_FIELD) value=[ctx.csrf];
                button class="pill secondary" type="submit" {
                    (ctx.text(Msg::UiOpenProject))
                    span class="visually-hidden" { " " (name) }
                }
            }
        }
    }
}

fn create(ctx: &Ctx<'_>, root: &Path) -> Markup {
    let spec = FieldId::Scope.spec();
    let choices = match spec.kind {
        Kind::Choice(choices) => choices,
        _ => &[],
    };
    let root = root.to_string_lossy();
    html! {
        section class="tile" aria-labelledby="new-title" {
            h2 id="new-title" { (Icon::FolderPlus) (ctx.text(Msg::UiNewProject)) }
            form class="field-grid" method="post" action="/projects" {
                input type="hidden" name=(CSRF_FIELD) value=[ctx.csrf];
                div class="field-row" {
                    label for="project-name" { (ctx.text(Msg::UiProjectDir)) }
                    input id="project-name" name="name" type="text" required
                        autocomplete="off" spellcheck="false" aria-describedby="project-name-help";
                    span class="help" id="project-name-help" {
                        (ctx.msg(Msg::UiProjectDirHelp, &[Arg::Text(root.as_ref().into())]))
                    }
                }
                div class="field-row" {
                    label for="project-scope" { (ctx.text(spec.label)) }
                    select id="project-scope" name="scope" aria-describedby="project-scope-help" {
                        @for choice in choices {
                            option value=(choice.name) { (ctx.text(choice.label)) }
                        }
                    }
                    span class="help" id="project-scope-help" { (ctx.text(spec.help)) }
                }
                div class="form-actions" {
                    button class="pill primary" type="submit" { (ctx.text(Msg::UiCreateProject)) }
                }
            }
        }
    }
}
