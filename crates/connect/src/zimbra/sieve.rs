/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;
use std::io::Write as _;

use vandelay_engine::sieve::lexer::{Kind, Token, tokenize};

const COMMENT: &[u8] = b"#";
const VARIABLE: &[u8] = b"${";
const ADD_FLAG: &[u8] = b"addflag";
const REMOVE_FLAG: &[u8] = b"removeflag";
const KEEP: &[u8] = b"keep";
const SEEN: &[u8] = b"\\Seen";
const FLAGGED: &[u8] = b"\\Flagged";
const REQUIRE_OPEN: &[u8] = b"require [";
const REQUIRE_CLOSE: &[u8] = b"];\n";
const LIST_SEPARATOR: &[u8] = b", ";
const RULE_HEADER: &[u8] = b"\n# ";
const FIRST_TAG_ID: u32 = 64;
const TAG_KEYWORD_SUFFIX: &str = ":FLAG";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cap {
    Fileinto,
    Copy,
    Reject,
    Ereject,
    Envelope,
    Body,
    Variables,
    Relational,
    AsciiNumeric,
    Imap4flags,
}

const CAPS: [(Cap, &[u8]); 10] = [
    (Cap::Fileinto, b"fileinto"),
    (Cap::Copy, b"copy"),
    (Cap::Reject, b"reject"),
    (Cap::Ereject, b"ereject"),
    (Cap::Envelope, b"envelope"),
    (Cap::Body, b"body"),
    (Cap::Variables, b"variables"),
    (Cap::Relational, b"relational"),
    (Cap::AsciiNumeric, b"comparator-i;ascii-numeric"),
    (Cap::Imap4flags, b"imap4flags"),
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Caps(u16);

impl Caps {
    fn add(&mut self, cap: Cap) {
        self.0 |= 1 << cap as u16;
    }

    fn has(self, cap: Cap) -> bool {
        self.0 & (1 << cap as u16) != 0
    }

    fn add_tag(&mut self, name: &[u8]) {
        if hashify::set_ignore_case!(name, "copy") {
            self.add(Cap::Copy);
        } else if hashify::set_ignore_case!(name, "count", "value") {
            self.add(Cap::Relational);
        }
    }

    fn add_string(&mut self, value: &[u8]) {
        if value.eq_ignore_ascii_case(b"i;ascii-numeric") {
            self.add(Cap::AsciiNumeric);
        }
        if memchr::memmem::find(value, VARIABLE).is_some() {
            self.add(Cap::Variables);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    Plain,
    Needs(Cap),
    If,
    Stop,
    Keep,
    Fileinto,
    Redirect,
    Tag,
    Flag,
    DisabledIf,
}

impl Word {
    fn of(name: &[u8]) -> Option<Word> {
        hashify::map_ignore_case!(name, Word,
            "if" => Word::If,
            "elsif" => Word::Plain,
            "else" => Word::Plain,
            "stop" => Word::Stop,
            "keep" => Word::Keep,
            "discard" => Word::Plain,
            "redirect" => Word::Redirect,
            "allof" => Word::Plain,
            "anyof" => Word::Plain,
            "not" => Word::Plain,
            "true" => Word::Plain,
            "false" => Word::Plain,
            "header" => Word::Plain,
            "address" => Word::Plain,
            "exists" => Word::Plain,
            "size" => Word::Plain,
            "fileinto" => Word::Fileinto,
            "reject" => Word::Needs(Cap::Reject),
            "ereject" => Word::Needs(Cap::Ereject),
            "envelope" => Word::Needs(Cap::Envelope),
            "body" => Word::Needs(Cap::Body),
            "set" => Word::Needs(Cap::Variables),
            "string" => Word::Needs(Cap::Variables),
            "tag" => Word::Tag,
            "flag" => Word::Flag,
            "disabled_if" => Word::DisabledIf,
        )
        .copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub id: u32,
    pub name: Box<str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirects {
    Carried,
    Kept,
}

#[derive(Debug, Clone, Copy)]
pub struct Account<'a> {
    pub tags: &'a [Tag],
    pub redirects: Redirects,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    Disabled,
    Unsupported(Box<str>),
    Flag(Box<str>),
    TagKeyword(Box<str>),
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Disabled => f.write_str("the rule is disabled in Zimbra"),
            Reason::Unsupported(word) => {
                write!(
                    f,
                    "it uses `{word}`, which Stalwart's Sieve does not support"
                )
            }
            Reason::Flag(flag) => {
                write!(
                    f,
                    "it sets the Zimbra flag \"{flag}\", which has no IMAP equivalent"
                )
            }
            Reason::TagKeyword(tag) => {
                write!(
                    f,
                    "it tags mail with \"{tag}\", which Zimbra IMAP shows under a keyword made from the tag's id, and no tag of that name was read from the account"
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub rule: Box<str>,
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    FlagAfterDelivery,
    RedirectKept,
    StopLost(Vec<Box<str>>),
}

impl fmt::Display for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Effect::FlagAfterDelivery => f.write_str(
                "tags or flags mail that an earlier action may already have filed; Zimbra applied every tag and flag to that copy too, Stalwart applies them only to copies filed after them",
            ),
            Effect::RedirectKept => f.write_str(
                "redirects mail, but forwarding in filters is turned off for this account (zimbraFeatureMailForwardingInFiltersEnabled), so Zimbra kept the message instead; the redirect is migrated as keep",
            ),
            Effect::StopLost(later) => {
                f.write_str("stopped filtering for the mail it matched and is not migrated, so the later rules")?;
                for (index, rule) in later.iter().enumerate() {
                    let separator = if index == 0 { " " } else { ", " };
                    write!(f, "{separator}\"{rule}\"")?;
                }
                f.write_str(" now also act on that mail")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub rule: Box<str>,
    pub effect: Effect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Converted {
    pub script: Option<Vec<u8>>,
    pub dropped: Vec<Dropped>,
    pub notes: Vec<Note>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: the Zimbra filter script cannot be parsed")]
pub struct Unparsable {
    pub line: u32,
}

struct Rule<'s> {
    name: Option<&'s [u8]>,
    line: u32,
    body: Vec<u8>,
}

struct Rewritten {
    body: Vec<u8>,
    caps: Caps,
    delivers: bool,
    flag_after_delivery: bool,
    redirect_kept: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct Block {
    hoist: Option<usize>,
    open: bool,
    statement: usize,
    chain_delivers: bool,
}

struct Rewriter<'s> {
    src: &'s [u8],
    statement: &'s [Token],
    start: usize,
    end: usize,
    body: Vec<u8>,
    caps: Caps,
    cursor: usize,
    blocks: Vec<Block>,
    action: Vec<u8>,
    flag_after_delivery: bool,
    redirect_kept: bool,
}

impl Converted {
    pub fn from_script(script: &[u8], account: Account<'_>) -> Result<Converted, Unparsable> {
        let tokens = tokenize(script).map_err(|error| Unparsable { line: error.line })?;
        let mut rules: Vec<Rule<'_>> = Vec::new();
        let mut dropped = Vec::new();
        let mut notes = Vec::new();
        let mut stopped = Vec::new();
        let mut caps = Caps::default();
        let mut delivered = false;
        let mut rest = tokens.as_slice();
        let mut gap_start = 0;
        while let Some(first) = rest.first() {
            let len = statement_len(script, rest).ok_or(Unparsable { line: first.line })?;
            let (statement, tail) = rest.split_at(len);
            rest = tail;
            if first.kind != Kind::Identifier {
                return Err(Unparsable { line: first.line });
            }
            let gap = script.get(gap_start..first.span.start).unwrap_or_default();
            let end = statement
                .last()
                .map_or(first.span.end, |token| token.span.end);
            gap_start = end;
            if first.name(script).eq_ignore_ascii_case(b"require") {
                continue;
            }
            let name = rule_name(gap);
            match Rewriter::new(script, statement, end).rewrite(account, delivered) {
                Ok(rewritten) => {
                    caps.0 |= rewritten.caps.0;
                    delivered |= rewritten.delivers;
                    for (happened, effect) in [
                        (rewritten.flag_after_delivery, Effect::FlagAfterDelivery),
                        (rewritten.redirect_kept, Effect::RedirectKept),
                    ] {
                        if happened {
                            notes.push(Note {
                                rule: label(name, first.line),
                                effect,
                            });
                        }
                    }
                    rules.push(Rule {
                        name,
                        line: first.line,
                        body: rewritten.body,
                    });
                }
                Err(reason) => {
                    let rule = label(name, first.line);
                    if reason != Reason::Disabled && stops(script, statement) {
                        stopped.push((rule.clone(), rules.len()));
                    }
                    dropped.push(Dropped { rule, reason });
                }
            }
        }
        for (rule, kept) in stopped {
            let later: Vec<Box<str>> = rules
                .get(kept..)
                .unwrap_or_default()
                .iter()
                .map(|later| label(later.name, later.line))
                .collect();
            if !later.is_empty() {
                notes.push(Note {
                    rule,
                    effect: Effect::StopLost(later),
                });
            }
        }
        if rules.is_empty() {
            return Ok(Converted {
                script: None,
                dropped,
                notes,
            });
        }
        let mut out = Vec::with_capacity(script.len().saturating_add(64));
        if caps.0 != 0 {
            out.extend_from_slice(REQUIRE_OPEN);
            let mut first = true;
            for (_, name) in CAPS.iter().filter(|(cap, _)| caps.has(*cap)) {
                if !first {
                    out.extend_from_slice(LIST_SEPARATOR);
                }
                first = false;
                Token::quote(name, &mut out);
            }
            out.extend_from_slice(REQUIRE_CLOSE);
        }
        for rule in &rules {
            match rule.name {
                Some(name) => {
                    out.extend_from_slice(RULE_HEADER);
                    out.extend_from_slice(name);
                    out.push(b'\n');
                }
                None => out.push(b'\n'),
            }
            out.extend_from_slice(&rule.body);
            out.push(b'\n');
        }
        Ok(Converted {
            script: Some(out),
            dropped,
            notes,
        })
    }
}

pub fn needs_tag_ids(script: &[u8]) -> bool {
    tokenize(script).is_ok_and(|tokens| {
        tokens.windows(2).any(|pair| {
            matches!(pair, [word, value] if word.kind == Kind::Identifier
                && word.name(script).eq_ignore_ascii_case(b"tag")
                && value.kind == Kind::Quoted
                && !is_keyword(&value.value(script)))
        })
    })
}

fn statement_len(src: &[u8], tokens: &[Token]) -> Option<usize> {
    let mut depth = 0u32;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            Kind::Special(b'{') => depth = depth.checked_add(1)?,
            Kind::Special(b'}') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && !chained(src, tokens.get(index + 1)) {
                    return Some(index + 1);
                }
            }
            Kind::Special(b';') if depth == 0 => return Some(index + 1),
            _ => {}
        }
    }
    None
}

fn chained(src: &[u8], next: Option<&Token>) -> bool {
    next.is_some_and(|next| {
        next.kind == Kind::Identifier && hashify::set_ignore_case!(next.name(src), "elsif", "else")
    })
}

fn rule_name(gap: &[u8]) -> Option<&[u8]> {
    gap.rsplit(|byte| *byte == b'\n')
        .filter_map(|line| line.trim_ascii().strip_prefix(COMMENT))
        .map(<[u8]>::trim_ascii)
        .find(|name| !name.is_empty())
}

fn label(name: Option<&[u8]>, line: u32) -> Box<str> {
    match name {
        Some(name) => lossy(name),
        None => format!("line {line}").into(),
    }
}

fn stops(src: &[u8], statement: &[Token]) -> bool {
    statement.iter().any(|token| {
        token.kind == Kind::Identifier && Word::of(token.name(src)) == Some(Word::Stop)
    })
}

impl<'s> Rewriter<'s> {
    fn new(src: &'s [u8], statement: &'s [Token], end: usize) -> Rewriter<'s> {
        let start = statement.first().map_or(end, |token| token.span.start);
        Rewriter {
            src,
            statement,
            start,
            end,
            body: Vec::with_capacity(end.saturating_sub(start).saturating_add(16)),
            caps: Caps::default(),
            cursor: start,
            blocks: vec![Block::default()],
            action: Vec::new(),
            flag_after_delivery: false,
            redirect_kept: false,
        }
    }

    fn rewrite(mut self, account: Account<'_>, delivered: bool) -> Result<Rewritten, Reason> {
        let src = self.src;
        let mut tokens = self.statement.iter().enumerate().peekable();
        while let Some((index, token)) = tokens.next() {
            let name = token.name(src);
            match token.kind {
                Kind::Special(b'{') => self.blocks.push(Block::default()),
                Kind::Special(b'}') => {
                    self.close(chained(src, tokens.peek().map(|(_, next)| *next)));
                }
                Kind::Special(_) | Kind::Number => {}
                Kind::Identifier => match Word::of(name) {
                    None => return Err(Reason::Unsupported(lossy(name))),
                    Some(Word::DisabledIf) if index == 0 => return Err(Reason::Disabled),
                    Some(Word::DisabledIf) => return Err(Reason::Unsupported(lossy(name))),
                    Some(Word::Plain) => {}
                    Some(Word::Needs(cap)) => self.caps.add(cap),
                    Some(Word::If) => {
                        self.advance(token.span.start);
                        if let Some(block) = self.blocks.last_mut() {
                            block.statement = self.body.len();
                        }
                    }
                    Some(Word::Stop) => {
                        if let Some(block) = self.blocks.last_mut() {
                            block.open = false;
                        }
                    }
                    Some(Word::Keep) => {
                        self.advance(token.span.start);
                        self.deliver();
                    }
                    Some(Word::Fileinto) => {
                        self.caps.add(Cap::Fileinto);
                        self.advance(token.span.start);
                        self.deliver();
                        while let Some((_, argument)) =
                            tokens.next_if(|(_, next)| next.kind == Kind::Tag)
                        {
                            self.caps.add_tag(argument.name(src));
                        }
                        if let Some((_, mailbox)) = tokens.next_if(|(_, next)| next.is_string()) {
                            self.mailbox(mailbox);
                        }
                    }
                    Some(Word::Redirect) => {
                        if account.redirects == Redirects::Kept {
                            self.copy_to(token.span.start);
                            self.deliver();
                            self.body.extend_from_slice(KEEP);
                            self.cursor = token.span.end;
                            while let Some((_, argument)) = tokens.next_if(|(_, next)| {
                                !matches!(next.kind, Kind::Special(b';' | b'{' | b'}'))
                            }) {
                                self.cursor = argument.span.end;
                            }
                            self.redirect_kept = true;
                        }
                    }
                    Some(Word::Tag) => {
                        let Some((_, value)) =
                            tokens.next_if(|(_, next)| next.kind == Kind::Quoted)
                        else {
                            return Err(Reason::Unsupported(lossy(name)));
                        };
                        let tag = value.value(src);
                        let Some(keyword) = tag_keyword(&tag, account.tags) else {
                            return Err(Reason::TagKeyword(lossy(&tag)));
                        };
                        self.set_action(ADD_FLAG, &keyword);
                    }
                    Some(Word::Flag) => {
                        let Some((_, value)) =
                            tokens.next_if(|(_, next)| next.kind == Kind::Quoted)
                        else {
                            return Err(Reason::Unsupported(lossy(name)));
                        };
                        let flag = value.value(src);
                        let Some(&(verb, keyword)) = flag_action(&flag) else {
                            return Err(Reason::Flag(lossy(&flag)));
                        };
                        self.set_action(verb, keyword);
                    }
                },
                Kind::Tag => self.caps.add_tag(name),
                Kind::Quoted | Kind::Text => self.caps.add_string(&token.value(src)),
            }
            if self.action.is_empty() {
                continue;
            }
            let Some((_, semicolon)) = tokens.next_if(|(_, next)| next.kind == Kind::Special(b';'))
            else {
                return Err(Reason::Unsupported(lossy(name)));
            };
            if self
                .place_action(index, token.span.start, delivered)
                .is_none()
            {
                return Err(Reason::Unsupported(lossy(name)));
            }
            self.cursor = semicolon.span.end;
            self.action.clear();
        }
        Ok(self.finish())
    }

    fn copy_to(&mut self, to: usize) {
        copy(self.src, self.cursor, to, &mut self.body);
    }

    fn advance(&mut self, to: usize) {
        self.copy_to(to);
        self.cursor = to;
    }

    fn deliver(&mut self) {
        let at = self.body.len();
        if let Some(block) = self.blocks.last_mut() {
            block.hoist.get_or_insert(at);
            block.open = true;
        }
    }

    fn close(&mut self, chained: bool) {
        if self.blocks.len() > 1
            && let Some(inner) = self.blocks.pop()
            && let Some(outer) = self.blocks.last_mut()
        {
            outer.open |= inner.open;
            outer.chain_delivers |= inner.hoist.is_some();
            if !chained {
                if outer.chain_delivers {
                    outer.hoist.get_or_insert(outer.statement);
                }
                outer.chain_delivers = false;
            }
        }
    }

    fn mailbox(&mut self, mailbox: &Token) {
        let value = mailbox.value(self.src);
        self.caps.add_string(&value);
        let trimmed = trim_separator(&value);
        if trimmed.len() != value.len() && !trimmed.is_empty() {
            self.copy_to(mailbox.span.start);
            Token::quote(trimmed, &mut self.body);
            self.cursor = mailbox.span.end;
        }
    }

    fn set_action(&mut self, verb: &[u8], keyword: &[u8]) {
        self.action.clear();
        self.action.extend_from_slice(verb);
        self.action.push(b' ');
        Token::quote(keyword, &mut self.action);
    }

    fn place_action(&mut self, index: usize, token_start: usize, delivered: bool) -> Option<()> {
        self.caps.add(Cap::Imap4flags);
        self.action.push(b';');
        let (current, enclosing) = self.blocks.split_last_mut()?;
        self.flag_after_delivery |=
            delivered || enclosing.iter().any(|block| block.hoist.is_some());
        match current.hoist.as_mut() {
            Some(at) => {
                let previous_end = index
                    .checked_sub(1)
                    .and_then(|previous| self.statement.get(previous))
                    .map_or(self.start, |previous| previous.span.end);
                copy(self.src, self.cursor, previous_end, &mut self.body);
                let indent = self
                    .body
                    .get(..*at)
                    .and_then(|head| head.rsplit(|byte| *byte == b'\n').next())
                    .filter(|line| line.iter().all(|byte| matches!(byte, b' ' | b'\t')));
                match indent {
                    Some(indent) => {
                        self.action.push(b'\n');
                        self.action.extend_from_slice(indent);
                    }
                    None => self.action.push(b' '),
                }
                self.body
                    .splice(*at..*at, self.action.iter().copied())
                    .for_each(drop);
                *at += self.action.len();
            }
            None => {
                copy(self.src, self.cursor, token_start, &mut self.body);
                self.body.extend_from_slice(&self.action);
            }
        }
        Some(())
    }

    fn finish(mut self) -> Rewritten {
        self.copy_to(self.end);
        Rewritten {
            delivers: self.blocks.first().is_some_and(|block| block.open),
            body: self.body,
            caps: self.caps,
            flag_after_delivery: self.flag_after_delivery,
            redirect_kept: self.redirect_kept,
        }
    }
}

fn trim_separator(mut path: &[u8]) -> &[u8] {
    while let [b'/', rest @ ..] = path {
        path = rest;
    }
    while let [rest @ .., b'/'] = path {
        path = rest;
    }
    path
}

fn is_keyword_byte(byte: u8) -> bool {
    byte.is_ascii_graphic()
        && !matches!(byte, b'(' | b')' | b'{' | b'%' | b'*' | b'"' | b']' | b'\\')
}

fn is_keyword(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(|byte| is_keyword_byte(*byte))
}

fn tag_keyword<'v>(name: &'v [u8], tags: &[Tag]) -> Option<Cow<'v, [u8]>> {
    if is_keyword(name) {
        return Some(Cow::Borrowed(name));
    }
    let tag = tags
        .iter()
        .find(|tag| tag.name.as_bytes().eq_ignore_ascii_case(name))?;
    let suffix = tag.id.checked_sub(FIRST_TAG_ID)?;
    let mut keyword = Vec::with_capacity(tag.name.len().saturating_add(16));
    keyword.extend(tag.name.bytes().filter(|byte| is_keyword_byte(*byte)));
    write!(keyword, "{TAG_KEYWORD_SUFFIX}{suffix}").ok()?;
    Some(Cow::Owned(keyword))
}

fn flag_action(flag: &[u8]) -> Option<&'static (&'static [u8], &'static [u8])> {
    hashify::map_ignore_case!(flag, (&'static [u8], &'static [u8]),
        "read" => (ADD_FLAG, SEEN),
        "unread" => (REMOVE_FLAG, SEEN),
        "flagged" => (ADD_FLAG, FLAGGED),
        "unflagged" => (REMOVE_FLAG, FLAGGED),
    )
}

fn copy(src: &[u8], from: usize, to: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(src.get(from..to).unwrap_or_default());
}

fn lossy(bytes: &[u8]) -> Box<str> {
    String::from_utf8_lossy(bytes).into()
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/zimbra/sieve/tests.rs"]
mod tests;
