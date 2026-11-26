/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use maud::{Markup, PreEscaped, html};
use pulldown_cmark::{
    Alignment, CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd, html as cmark,
};
use vandelay_migrate::flow::id::GuideId;

use crate::render::RenderCtx;

const FOCUSABLE_CODE_BLOCK: &str = "\n<pre tabindex=\"0\"><code>";
const SCROLLING_TABLE_OPEN: &str = "\n<div class=\"guide-table\" tabindex=\"0\">";
const SCROLLING_TABLE_CLOSE: &str = "</div>\n";

pub fn render(rc: &RenderCtx<'_>, guide: GuideId) -> Markup {
    html! {
        section class="tile guide" data-guide=(guide.name()) aria-label=(rc.text(guide.title())) {
            div class="prose" { (PreEscaped(markdown(rc, guide))) }
        }
    }
}

pub fn markdown(rc: &RenderCtx<'_>, guide: GuideId) -> String {
    let mut source = String::new();
    guide.write_markdown(rc.locale, &mut source);
    to_html(&source)
}

pub fn to_html(source: &str) -> String {
    let events = Parser::new_ext(source, Options::ENABLE_TABLES).flat_map(|event| {
        match event {
            Event::Html(raw) | Event::InlineHtml(raw) => [Some(Event::Text(raw)), None],
            Event::Start(Tag::Table(mut alignments)) => {
                alignments.fill(Alignment::None);
                [
                    Some(Event::Html(CowStr::Borrowed(SCROLLING_TABLE_OPEN))),
                    Some(Event::Start(Tag::Table(alignments))),
                ]
            }
            Event::End(TagEnd::Table) => [
                Some(Event::End(TagEnd::Table)),
                Some(Event::Html(CowStr::Borrowed(SCROLLING_TABLE_CLOSE))),
            ],
            Event::Start(Tag::Heading {
                level,
                id,
                classes,
                attrs,
            }) => [
                Some(Event::Start(Tag::Heading {
                    level: demote(level),
                    id,
                    classes,
                    attrs,
                })),
                None,
            ],
            Event::End(TagEnd::Heading(level)) => {
                [Some(Event::End(TagEnd::Heading(demote(level)))), None]
            }
            Event::Start(Tag::CodeBlock(_)) => [
                Some(Event::Html(CowStr::Borrowed(FOCUSABLE_CODE_BLOCK))),
                None,
            ],
            other => [Some(other), None],
        }
        .into_iter()
        .flatten()
    });
    let mut out = String::with_capacity(source.len() + source.len() / 2);
    cmark::push_html(&mut out, events);
    out
}

const fn demote(level: HeadingLevel) -> HeadingLevel {
    match level {
        HeadingLevel::H1 => HeadingLevel::H2,
        HeadingLevel::H2 => HeadingLevel::H3,
        HeadingLevel::H3 => HeadingLevel::H4,
        HeadingLevel::H4 => HeadingLevel::H5,
        HeadingLevel::H5 | HeadingLevel::H6 => HeadingLevel::H6,
    }
}
