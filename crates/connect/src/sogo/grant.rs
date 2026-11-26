/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use quick_xml::NsReader;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use vandelay_engine::dav::href::Href;

const DAV_NS: &str = "DAV:";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Grant {
    pub owner: Option<String>,
    pub all: bool,
}

impl Grant {
    pub fn parse(body: &[u8]) -> Result<Grant, quick_xml::Error> {
        let mut reader = NsReader::from_reader(body);
        let mut grant = Grant::default();
        let (mut privileges, mut owner, mut href) = (false, false, false);
        loop {
            let (ns, event) = reader.read_resolved_event()?;
            let dav = matches!(&ns, ResolveResult::Bound(ns) if ns.as_ref() == DAV_NS);
            match event {
                Event::Start(start) if dav => match Tag::of(start.local_name().as_ref()) {
                    Some(Tag::Privileges) => privileges = true,
                    Some(Tag::All) => grant.all |= privileges,
                    Some(Tag::Owner) => owner = true,
                    Some(Tag::Href) => href = owner && grant.owner.is_none(),
                    None => {}
                },
                Event::Empty(empty) if dav && privileges => {
                    grant.all |= Tag::of(empty.local_name().as_ref()) == Some(Tag::All);
                }
                Event::Text(text) if href => {
                    grant.owner = Some(text.into_inner().trim().to_owned());
                }
                Event::End(end) if dav => match Tag::of(end.local_name().as_ref()) {
                    Some(Tag::Privileges) => privileges = false,
                    Some(Tag::Owner) => owner = false,
                    Some(Tag::Href) => href = false,
                    Some(Tag::All) | None => {}
                },
                Event::Eof => return Ok(grant),
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    Privileges,
    All,
    Owner,
    Href,
}

impl Tag {
    fn of(name: &str) -> Option<Tag> {
        hashify::map!(name.as_bytes(), Tag,
            "current-user-privilege-set" => Tag::Privileges,
            "all" => Tag::All,
            "owner" => Tag::Owner,
            "href" => Tag::Href,
        )
        .copied()
    }
}

pub(super) fn same_principal(principal: &str, owner: &str) -> bool {
    match (
        Href::resolve(principal, ""),
        Href::resolve(principal, owner),
    ) {
        (Ok(principal), Ok(owner)) => {
            principal.origin() == owner.origin()
                && Href::from_url(&principal).as_str().trim_end_matches('/')
                    == Href::from_url(&owner).as_str().trim_end_matches('/')
        }
        _ => false,
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/sogo/grant/tests.rs"]
mod tests;
