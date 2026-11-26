/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::mem;
use std::ops::Range;

use memchr::memmem;

use super::lexer::{Kind, Token, tokenize};
use crate::jmap::wire::common::JmapId;

pub const MANAGED_SCRIPT: &str = "managed";
const MAILBOXID: &[u8] = b"mailboxid";
const INCLUDE: &[u8] = b"include";
const VARIABLES: &[u8] = b"variables";
const ENCODED_CHARACTER: &[u8] = b"encoded-character";
const VARIABLE: &[u8] = b"${";
const MANAGED_INCLUDE: &[u8] = b"include :personal :optional \"managed\";";
const CRLF: &[u8] = b"\r\n";

#[derive(Debug, Clone, Default)]
pub struct MailboxMap {
    targets: Vec<TargetMailbox>,
    exact: HashMap<Box<str>, Slot>,
    folded: HashMap<Box<str>, Slot>,
    source_ids: HashMap<Box<str>, Slot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Target(usize),
    Unmapped,
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup<'m> {
    Target(&'m TargetMailbox),
    Unmapped,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetMailbox {
    pub id: JmapId,
    pub path: Box<str>,
}

pub struct Rewrite<'a> {
    pub mailboxes: &'a MailboxMap,
    pub inject_managed_include: bool,
    pub renamed_scripts: &'a [(Box<str>, Box<str>)],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewritten<'s> {
    pub script: Cow<'s, [u8]>,
    pub report: Vec<SieveIssue>,
}

impl Rewritten<'_> {
    pub fn unmapped_mailbox(&self) -> Option<&str> {
        self.report.iter().find_map(|issue| match issue {
            SieveIssue::UnmappedMailbox(mailbox) => Some(&**mailbox),
            _ => None,
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScriptRefs {
    pub includes_managed: bool,
    pub mailbox_ids: Vec<Box<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SieveIssue {
    UnknownMailbox(Box<str>),
    UnmappedMailbox(Box<str>),
    UnknownMailboxId(Box<str>),
    Dynamic { line: u32 },
    GlobalInclude(Box<str>),
    Unparsable { line: u32 },
    UnparsableActive { line: u32 },
}

impl MailboxMap {
    pub fn insert(&mut self, source_name: impl Into<Box<str>>, target: TargetMailbox) {
        let slot = Slot::Target(self.targets.len());
        self.targets.push(target);
        self.insert_slot(source_name.into(), slot);
    }

    pub fn insert_unmapped(&mut self, source_name: impl Into<Box<str>>) {
        self.insert_slot(source_name.into(), Slot::Unmapped);
    }

    pub fn insert_source_id(
        &mut self,
        source_id: impl Into<Box<str>>,
        target: Option<TargetMailbox>,
    ) {
        let slot = match target {
            Some(target) => {
                self.targets.push(target);
                Slot::Target(self.targets.len() - 1)
            }
            None => Slot::Unmapped,
        };
        slot.merge_into(&mut self.source_ids, source_id.into(), &self.targets);
    }

    pub fn get(&self, source_name: &str) -> Lookup<'_> {
        let slot = match self.exact.get(source_name) {
            Some(slot) => Some(*slot),
            None => self.folded.get(&*source_name.to_lowercase()).copied(),
        };
        self.lookup(slot)
    }

    pub fn get_by_source_id(&self, source_id: &str) -> Lookup<'_> {
        self.lookup(self.source_ids.get(source_id).copied())
    }

    fn lookup(&self, slot: Option<Slot>) -> Lookup<'_> {
        match slot {
            Some(Slot::Target(index)) => self
                .targets
                .get(index)
                .map_or(Lookup::Unknown, Lookup::Target),
            Some(Slot::Unmapped) => Lookup::Unmapped,
            Some(Slot::Ambiguous) | None => Lookup::Unknown,
        }
    }

    fn insert_slot(&mut self, name: Box<str>, slot: Slot) {
        slot.merge_into(
            &mut self.folded,
            name.to_lowercase().into_boxed_str(),
            &self.targets,
        );
        self.exact.insert(name, slot);
    }
}

impl Slot {
    fn merge_into(
        self,
        slots: &mut HashMap<Box<str>, Slot>,
        key: Box<str>,
        targets: &[TargetMailbox],
    ) {
        match slots.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(self);
            }
            Entry::Occupied(mut entry) => {
                if !entry.get().same_as(self, targets) {
                    entry.insert(Slot::Ambiguous);
                }
            }
        }
    }

    fn same_as(self, other: Slot, targets: &[TargetMailbox]) -> bool {
        match (self, other) {
            (Slot::Target(a), Slot::Target(b)) => targets.get(a) == targets.get(b),
            (a, b) => a == b,
        }
    }
}

#[derive(Clone, Copy)]
enum Construct {
    Require,
    FileInto,
    Fcc,
    MailboxExists,
    MailboxIdExists,
    Metadata,
    MetadataExists,
    SpecialUseExists,
    Include,
}

#[derive(Clone, Copy)]
enum MailboxId {
    Mapped,
    Unmapped,
    Unknown,
}

enum Arg {
    Tag(usize),
    Number,
    Str(usize),
    List { open: usize, close: usize },
}

struct Edit {
    at: usize,
    remove_to: usize,
    insert: Vec<u8>,
}

struct Pass<'r, 's> {
    src: &'s [u8],
    tokens: &'r [Token],
    rw: &'r Rewrite<'r>,
    args: Vec<Arg>,
    edits: Vec<Edit>,
    report: Vec<SieveIssue>,
    mailboxid_added: bool,
    managed_included: bool,
    capabilities: Vec<Cow<'s, [u8]>>,
    first_require: Option<usize>,
    after_requires: usize,
}

impl Rewrite<'_> {
    pub fn apply<'s>(&self, script: &'s [u8]) -> Rewritten<'s> {
        let tokens = match tokenize(script) {
            Ok(tokens) => tokens,
            Err(e) => {
                let issue = if self.inject_managed_include {
                    SieveIssue::UnparsableActive { line: e.line }
                } else {
                    SieveIssue::Unparsable { line: e.line }
                };
                return Rewritten {
                    script: Cow::Borrowed(script),
                    report: vec![issue],
                };
            }
        };
        let mut pass = Pass::new(script, &tokens, self);
        pass.walk();
        pass.finish();
        let script = if pass.edits.is_empty() {
            Cow::Borrowed(script)
        } else {
            Cow::Owned(pass.apply())
        };
        Rewritten {
            script,
            report: pass.report,
        }
    }
}

pub fn script_refs(script: &[u8]) -> Option<ScriptRefs> {
    let tokens = tokenize(script).ok()?;
    let mailboxes = MailboxMap::default();
    let rw = Rewrite {
        mailboxes: &mailboxes,
        inject_managed_include: false,
        renamed_scripts: &[],
    };
    Some(Pass::new(script, &tokens, &rw).refs())
}

impl<'r, 's> Pass<'r, 's> {
    fn new(src: &'s [u8], tokens: &'r [Token], rw: &'r Rewrite<'r>) -> Self {
        Pass {
            src,
            tokens,
            rw,
            args: Vec::new(),
            edits: Vec::new(),
            report: Vec::new(),
            mailboxid_added: false,
            managed_included: false,
            capabilities: Vec::new(),
            first_require: None,
            after_requires: 0,
        }
    }

    fn refs(&mut self) -> ScriptRefs {
        let mut refs = ScriptRefs::default();
        let mut index = 0;
        let mut args = mem::take(&mut self.args);
        while let Some(token) = self.tokens.get(index) {
            index += 1;
            if token.kind != Kind::Identifier {
                continue;
            }
            let next = self.args_into(index, &mut args);
            let construct = hashify::map_ignore_case!(token.raw(self.src), Construct,
                "require" => Construct::Require,
                "fileinto" => Construct::FileInto,
                "vacation" => Construct::Fcc,
                "notify" => Construct::Fcc,
                "mailboxidexists" => Construct::MailboxIdExists,
                "include" => Construct::Include,
            )
            .copied();
            match construct {
                Some(Construct::Require) => self.require(&args),
                Some(Construct::Include) => refs.includes_managed |= self.includes_managed(&args),
                Some(Construct::FileInto | Construct::Fcc) => {
                    if let Some(id) = self
                        .tag_value(&args, MAILBOXID)
                        .and_then(|at| self.static_string(at))
                    {
                        refs.mailbox_ids.push(id);
                    }
                }
                Some(Construct::MailboxIdExists) => {
                    if let Some(arg) = args.iter().find(|a| !matches!(a, Arg::Tag(_))) {
                        self.each_string(arg, |pass, at| {
                            refs.mailbox_ids.extend(pass.static_string(at));
                        });
                    }
                }
                _ => {}
            }
            index = next;
        }
        self.args = args;
        refs
    }

    fn includes_managed(&self, args: &[Arg]) -> bool {
        let Some(&Arg::Str(at)) = args.last() else {
            return false;
        };
        self.tag(args, b"global").is_none()
            && self.token(at).is_some_and(|token| {
                token
                    .value(self.src)
                    .eq_ignore_ascii_case(MANAGED_SCRIPT.as_bytes())
            })
    }

    fn walk(&mut self) {
        let mut leading = true;
        let mut index = 0;
        let mut args = mem::take(&mut self.args);
        while let Some(token) = self.tokens.get(index) {
            index += 1;
            if token.kind != Kind::Identifier {
                if leading && token.kind != Kind::Special(b';') {
                    leading = false;
                }
                continue;
            }
            let next = self.args_into(index, &mut args);
            let construct = hashify::map_ignore_case!(token.raw(self.src), Construct,
                "require" => Construct::Require,
                "fileinto" => Construct::FileInto,
                "vacation" => Construct::Fcc,
                "notify" => Construct::Fcc,
                "mailboxexists" => Construct::MailboxExists,
                "mailboxidexists" => Construct::MailboxIdExists,
                "metadata" => Construct::Metadata,
                "metadataexists" => Construct::MetadataExists,
                "specialuse_exists" => Construct::SpecialUseExists,
                "include" => Construct::Include,
            )
            .copied();
            match construct {
                Some(Construct::Require) => {
                    self.require(&args);
                    if leading
                        && let Some(end) = self
                            .tokens
                            .get(next)
                            .filter(|t| t.kind == Kind::Special(b';'))
                    {
                        self.after_requires = end.span.end;
                    }
                }
                Some(Construct::FileInto) => self.file_into(&args),
                Some(Construct::Fcc) => self.fcc(&args),
                Some(Construct::MailboxExists) => {
                    if let Some(arg) = args.iter().find(|a| !matches!(a, Arg::Tag(_))) {
                        self.each_string(arg, |pass, at| {
                            pass.mailbox(at);
                        });
                    }
                }
                Some(Construct::MailboxIdExists) => {
                    if let Some(arg) = args.iter().find(|a| !matches!(a, Arg::Tag(_))) {
                        self.each_string(arg, |pass, at| match pass.source_mailbox_id(at) {
                            Some(MailboxId::Unmapped) => pass.report_unmapped(at),
                            Some(MailboxId::Unknown) => pass.report_unknown_id(at),
                            Some(MailboxId::Mapped) | None => {}
                        });
                    }
                }
                Some(Construct::Metadata) => self.positional_from_end(&args, 3),
                Some(Construct::MetadataExists) => self.positional_from_end(&args, 2),
                Some(Construct::SpecialUseExists) => {
                    let mut positional = args.iter().filter(|a| !matches!(a, Arg::Tag(_)));
                    if let (Some(&Arg::Str(at)), Some(_), None) =
                        (positional.next(), positional.next(), positional.next())
                    {
                        self.mailbox(at);
                    }
                }
                Some(Construct::Include) => self.include(index - 1, &args),
                None => {}
            }
            if construct.is_none_or(|c| !matches!(c, Construct::Require)) {
                leading = false;
            }
            index = next;
        }
        self.args = args;
    }

    fn args_into(&self, mut index: usize, args: &mut Vec<Arg>) -> usize {
        args.clear();
        while let Some(token) = self.tokens.get(index) {
            match token.kind {
                Kind::Tag => args.push(Arg::Tag(index)),
                Kind::Number => args.push(Arg::Number),
                Kind::Quoted | Kind::Text => args.push(Arg::Str(index)),
                Kind::Special(b'[') => {
                    let open = index;
                    let close = self
                        .tokens
                        .get(index..)
                        .and_then(|rest| rest.iter().position(|t| t.kind == Kind::Special(b']')))
                        .map_or(self.tokens.len(), |n| index + n);
                    args.push(Arg::List { open, close });
                    index = close;
                }
                _ => break,
            }
            index += 1;
        }
        index
    }

    fn token(&self, at: usize) -> Option<&Token> {
        self.tokens.get(at)
    }

    fn static_string(&self, at: usize) -> Option<Box<str>> {
        let value = self.token(at)?.value(self.src);
        (!self.is_dynamic(&value)).then(|| String::from_utf8_lossy(&value).into())
    }

    fn each_string(&mut self, arg: &Arg, mut each: impl FnMut(&mut Self, usize)) {
        match *arg {
            Arg::Str(at) => each(self, at),
            Arg::List { open, close } => {
                for at in open + 1..close {
                    if self.token(at).is_some_and(Token::is_string) {
                        each(self, at);
                    }
                }
            }
            Arg::Tag(_) | Arg::Number => {}
        }
    }

    fn require(&mut self, args: &[Arg]) {
        let Some(arg) = args.first() else {
            return;
        };
        if self.first_require.is_none()
            && let Arg::Str(at) | Arg::List { open: at, .. } = *arg
        {
            self.first_require = Some(at);
        }
        let (src, tokens) = (self.src, self.tokens);
        self.each_string(arg, |pass, at| {
            if let Some(token) = tokens.get(at) {
                pass.capabilities.push(token.value(src));
            }
        });
    }

    fn tag(&self, args: &[Arg], name: &[u8]) -> Option<usize> {
        args.iter().find_map(|a| match a {
            Arg::Tag(at)
                if self
                    .token(*at)
                    .is_some_and(|t| t.name(self.src).eq_ignore_ascii_case(name)) =>
            {
                Some(*at)
            }
            _ => None,
        })
    }

    fn tag_value(&self, args: &[Arg], name: &[u8]) -> Option<usize> {
        let tag = self.tag(args, name)?;
        args.iter().find_map(|a| match a {
            Arg::Str(at) if *at == tag + 1 => Some(*at),
            _ => None,
        })
    }

    fn file_into(&mut self, args: &[Arg]) {
        let Some(&Arg::Str(mailbox)) = args.last() else {
            return;
        };
        let insert_at = self.token(mailbox).map(|t| t.span.start);
        self.targeted(args, mailbox, insert_at);
    }

    fn fcc(&mut self, args: &[Arg]) {
        let (Some(fcc), Some(mailbox)) = (self.tag(args, b"fcc"), self.tag_value(args, b"fcc"))
        else {
            return;
        };
        let insert_at = self.token(fcc).map(|t| t.span.start);
        self.targeted(args, mailbox, insert_at);
    }

    fn source_mailbox_id(&mut self, at: usize) -> Option<MailboxId> {
        let token = self.tokens.get(at)?;
        let value = token.value(self.src);
        if self.is_dynamic(&value) {
            return None;
        }
        let mailboxes: &'r MailboxMap = self.rw.mailboxes;
        let Ok(source_id) = str::from_utf8(&value) else {
            return Some(MailboxId::Unknown);
        };
        match mailboxes.get_by_source_id(source_id) {
            Lookup::Target(target) => {
                if *value != *target.id.0.as_bytes() {
                    self.replace_string(token.span.clone(), target.id.0.as_bytes());
                }
                Some(MailboxId::Mapped)
            }
            Lookup::Unmapped => Some(MailboxId::Unmapped),
            Lookup::Unknown => Some(MailboxId::Unknown),
        }
    }

    fn report_unmapped(&mut self, at: usize) {
        if let Some(token) = self.tokens.get(at) {
            self.report.push(SieveIssue::UnmappedMailbox(
                String::from_utf8_lossy(&token.value(self.src)).into(),
            ));
        }
    }

    fn report_unknown_id(&mut self, at: usize) {
        if let Some(token) = self.tokens.get(at) {
            self.report.push(SieveIssue::UnknownMailboxId(
                String::from_utf8_lossy(&token.value(self.src)).into(),
            ));
        }
    }

    fn drop_mailboxid(&mut self, args: &[Arg], mailbox: usize) {
        if let (Some(tag), Some(id)) = (self.tag(args, MAILBOXID), self.tag_value(args, MAILBOXID))
            && id != mailbox
            && let (Some(start), Some(value), Some(end)) =
                (self.token(tag), self.token(id), self.token(id + 1))
            && !self.is_dynamic(&value.value(self.src))
        {
            self.edits.push(Edit {
                at: start.span.start,
                remove_to: end.span.start,
                insert: Vec::new(),
            });
        }
    }

    fn replace_string(&mut self, span: Range<usize>, value: &[u8]) {
        let mut insert = Vec::with_capacity(value.len() + 2);
        Token::quote(value, &mut insert);
        self.edits.push(Edit {
            at: span.start,
            remove_to: span.end,
            insert,
        });
    }

    fn targeted(&mut self, args: &[Arg], mailbox: usize, insert_at: Option<usize>) {
        if let Some(id) = self.tag_value(args, MAILBOXID).filter(|id| *id != mailbox) {
            match self.source_mailbox_id(id) {
                Some(MailboxId::Mapped) => {
                    let reported = self.report.len();
                    self.mailbox(mailbox);
                    self.report.truncate(reported);
                    return;
                }
                Some(MailboxId::Unmapped) => {
                    self.report_unmapped(mailbox);
                    return;
                }
                Some(MailboxId::Unknown) | None => {}
            }
        }
        let reported = self.report.len();
        let Some(target) = self.mailbox(mailbox) else {
            if matches!(
                self.report.get(reported),
                Some(SieveIssue::UnknownMailbox(_) | SieveIssue::Dynamic { .. })
            ) {
                self.drop_mailboxid(args, mailbox);
            }
            return;
        };
        if self.tag(args, b"specialuse").is_some() {
            return;
        }
        match self.tag_value(args, MAILBOXID) {
            Some(existing) => {
                let Some(token) = self.token(existing) else {
                    return;
                };
                let (line, span) = (token.line, token.span.clone());
                let value = token.value(self.src);
                if self.is_dynamic(&value) {
                    self.report.push(SieveIssue::Dynamic { line });
                } else if *value != *target.id.0.as_bytes() {
                    self.replace_string(span, target.id.0.as_bytes());
                }
            }
            None => {
                if let Some(at) = insert_at {
                    let mut insert = b":mailboxid ".to_vec();
                    Token::quote(target.id.0.as_bytes(), &mut insert);
                    insert.push(b' ');
                    self.edits.push(Edit {
                        at,
                        remove_to: at,
                        insert,
                    });
                    self.mailboxid_added = true;
                }
            }
        }
    }

    fn positional_from_end(&mut self, args: &[Arg], from_end: usize) {
        if let Some(&Arg::Str(at)) = args
            .len()
            .checked_sub(from_end)
            .and_then(|index| args.get(index))
        {
            self.mailbox(at);
        }
    }

    fn is_dynamic(&self, value: &[u8]) -> bool {
        memmem::find(value, VARIABLE).is_some()
            && (self.has_capability(VARIABLES) || self.has_capability(ENCODED_CHARACTER))
    }

    fn mailbox(&mut self, at: usize) -> Option<&'r TargetMailbox> {
        let mailboxes: &'r MailboxMap = self.rw.mailboxes;
        let token = self.tokens.get(at)?;
        let value = token.value(self.src);
        if self.is_dynamic(&value) {
            self.report.push(SieveIssue::Dynamic { line: token.line });
            return None;
        }
        let Ok(name) = str::from_utf8(&value) else {
            self.report.push(SieveIssue::UnknownMailbox(
                String::from_utf8_lossy(&value).into(),
            ));
            return None;
        };
        let target = match mailboxes.get(name) {
            Lookup::Target(target) => target,
            Lookup::Unmapped => {
                self.report.push(SieveIssue::UnmappedMailbox(name.into()));
                return None;
            }
            Lookup::Unknown => {
                self.report.push(SieveIssue::UnknownMailbox(name.into()));
                return None;
            }
        };
        if *target.path != *name {
            self.replace_string(token.span.clone(), target.path.as_bytes());
        }
        Some(target)
    }

    fn include(&mut self, keyword: usize, args: &[Arg]) {
        let Some(&Arg::Str(at)) = args.last() else {
            return;
        };
        let Some(token) = self.token(at) else {
            return;
        };
        let span = token.span.clone();
        let name = token.value(self.src);
        if self.tag(args, b"global").is_some() {
            self.report.push(SieveIssue::GlobalInclude(
                String::from_utf8_lossy(&name).into(),
            ));
            return;
        }
        if let Some((_, to)) = self
            .rw
            .renamed_scripts
            .iter()
            .find(|(from, _)| *from.as_bytes() == *name)
        {
            self.replace_string(span, to.as_bytes());
            return;
        }
        if !name.eq_ignore_ascii_case(MANAGED_SCRIPT.as_bytes()) {
            return;
        }
        self.managed_included = true;
        if self.rw.inject_managed_include
            && self.tag(args, b"optional").is_none()
            && let Some(keyword) = self.token(keyword)
        {
            let end = keyword.span.end;
            self.edits.push(Edit {
                at: end,
                remove_to: end,
                insert: b" :optional".to_vec(),
            });
        }
    }

    fn has_capability(&self, name: &[u8]) -> bool {
        self.capabilities
            .iter()
            .any(|c| c.eq_ignore_ascii_case(name))
    }

    fn finish(&mut self) {
        let inject = self.rw.inject_managed_include && !self.managed_included;
        let missing = [
            (inject && !self.has_capability(INCLUDE)).then_some(INCLUDE),
            (self.mailboxid_added && !self.has_capability(MAILBOXID)).then_some(MAILBOXID),
        ];
        let missing = || missing.iter().flatten().copied();
        let newline: &[u8] = if memmem::find(self.src, CRLF).is_some() {
            CRLF
        } else {
            b"\n"
        };
        let tokens = self.tokens;
        let mut header = Vec::new();
        if missing().next().is_some() {
            match self
                .first_require
                .and_then(|at| Some((at, tokens.get(at)?)))
            {
                Some((at, token)) if token.kind == Kind::Special(b'[') => {
                    let rest = tokens.get(at + 1..).unwrap_or_default();
                    if let Some(close) = rest.iter().find(|t| t.kind == Kind::Special(b']')) {
                        let empty = rest.first().is_some_and(|t| t.kind == Kind::Special(b']'));
                        let mut insert = Vec::new();
                        for (i, cap) in missing().enumerate() {
                            if i > 0 || !empty {
                                insert.extend_from_slice(b", ");
                            }
                            Token::quote(cap, &mut insert);
                        }
                        self.edits.push(Edit {
                            at: close.span.start,
                            remove_to: close.span.start,
                            insert,
                        });
                    }
                }
                Some((_, token)) => {
                    let mut insert = b"[".to_vec();
                    insert.extend_from_slice(token.raw(self.src));
                    for cap in missing() {
                        insert.extend_from_slice(b", ");
                        Token::quote(cap, &mut insert);
                    }
                    insert.push(b']');
                    self.edits.push(Edit {
                        at: token.span.start,
                        remove_to: token.span.end,
                        insert,
                    });
                }
                None => {
                    header.extend_from_slice(b"require ");
                    let many = missing().nth(1).is_some();
                    if many {
                        header.push(b'[');
                    }
                    for (i, cap) in missing().enumerate() {
                        if i > 0 {
                            header.extend_from_slice(b", ");
                        }
                        Token::quote(cap, &mut header);
                    }
                    if many {
                        header.push(b']');
                    }
                    header.push(b';');
                    header.extend_from_slice(newline);
                }
            }
        }
        if inject {
            if self.after_requires == 0 {
                header.extend_from_slice(MANAGED_INCLUDE);
                header.extend_from_slice(newline);
            } else {
                let mut insert = Vec::with_capacity(newline.len() + MANAGED_INCLUDE.len());
                insert.extend_from_slice(newline);
                insert.extend_from_slice(MANAGED_INCLUDE);
                self.edits.push(Edit {
                    at: self.after_requires,
                    remove_to: self.after_requires,
                    insert,
                });
            }
        }
        if !header.is_empty() {
            self.edits.push(Edit {
                at: 0,
                remove_to: 0,
                insert: header,
            });
        }
    }

    fn apply(&mut self) -> Vec<u8> {
        self.edits.sort_by_key(|e| (e.at, e.remove_to));
        let extra: usize = self.edits.iter().map(|e| e.insert.len()).sum();
        let mut out = Vec::with_capacity(self.src.len() + extra);
        let mut cursor = 0;
        for edit in &self.edits {
            if edit.at < cursor {
                continue;
            }
            out.extend_from_slice(self.src.get(cursor..edit.at).unwrap_or_default());
            out.extend_from_slice(&edit.insert);
            cursor = edit.remove_to;
        }
        out.extend_from_slice(self.src.get(cursor..).unwrap_or_default());
        out
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sieve/rewrite/tests.rs"]
mod tests;
