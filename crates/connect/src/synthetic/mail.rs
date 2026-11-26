/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::io::Write as _;

use encodify::base64::STANDARD;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;

use super::Plan;
use super::directory::Account;
use super::rng::{Rng, Stream};

pub const MIN_MESSAGE: u64 = 1024;
pub const MAX_MESSAGE: u64 = 64 << 20;
pub const MAX_MESSAGES: u64 = 100_000;
const STEP_SHARE: u64 = 20;
const INBOX_PERCENT: u64 = 50;
const MOVE_PERCENT: u64 = 2;
const FLAG_PERCENT: u64 = 5;
const SEEN_PERCENT: u64 = 70;
const FLAGGED_PERCENT: u64 = 5;
const ANSWERED_PERCENT: u64 = 10;
const ATTACH_MIN: u64 = 8192;
const ATTACH_TEXT: u64 = 2048;
const BASE64_LINE: usize = 57;
const BASE_TIME: i64 = 1_577_836_800;
const SPAN_SECS: u64 = 4 * 365 * 86_400;
const STEP_SECS: i64 = 86_400;
const SENDERS: u64 = 500;
const LINE_WIDTH: usize = 72;
const STANDARD_FOLDERS: [&str; 5] = [".Sent", ".Drafts", ".Trash", ".Junk", ".Archive"];
const FLAG_DRAFT: u8 = 1;
const FLAG_FLAGGED: u8 = 2;
const FLAG_ANSWERED: u8 = 4;
const FLAG_SEEN: u8 = 8;
const FLAG_LETTERS: [(u8, char); 4] = [
    (FLAG_DRAFT, 'D'),
    (FLAG_FLAGGED, 'F'),
    (FLAG_ANSWERED, 'R'),
    (FLAG_SEEN, 'S'),
];
const WORDS: &[&str] = &[
    "the",
    "quarterly",
    "report",
    "meeting",
    "agenda",
    "please",
    "review",
    "attached",
    "budget",
    "schedule",
    "project",
    "update",
    "thanks",
    "regards",
    "team",
    "customer",
    "invoice",
    "status",
    "deadline",
    "draft",
    "proposal",
    "contract",
    "notes",
    "follow",
    "up",
    "on",
    "for",
    "and",
    "with",
    "next",
    "week",
    "today",
    "tomorrow",
    "release",
    "server",
    "migration",
    "mailbox",
];
const UNICODE_WORDS: &[&str] = &[
    "réunion",
    "Größe",
    "naïve",
    "café",
    "smörgåsbord",
    "日本語",
    "привет",
    "Ελλάδα",
    "żółw",
    "façade",
    "jalapeño",
    "coöperate",
];
const SUBJECTS: &[&str] = &[
    "Quarterly report",
    "Meeting agenda",
    "Invoice due",
    "Project update",
    "Re: schedule",
    "Contract draft",
    "Status for next week",
];
const UNICODE_SUBJECTS: &[&str] = &[
    "Réunion de l'équipe",
    "Größenänderung bestätigt",
    "会議の議題",
    "Отчёт за квартал",
    "Περίληψη συνάντησης",
];

pub struct Mail {
    pub folders: Vec<Box<str>>,
    pub base: u64,
    pub per_step: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message {
    pub index: u64,
    pub folder: usize,
    pub flags: u8,
    pub size: u64,
    pub unix: i64,
    pub attachment: bool,
    pub unicode: bool,
    pub sender: u64,
}

impl Mail {
    pub fn new(plan: &Plan, account: &Account) -> Mail {
        let mut rng = Rng::new(plan.seed, Stream::Account, &[account.ordinal, 2]);
        let wanted = rng.between(plan.folders.min.into(), plan.folders.max.into());
        let mut folders: Vec<Box<str>> = Vec::with_capacity(usize::try_from(wanted).unwrap_or(0));
        let mut depths: Vec<u32> = Vec::with_capacity(folders.capacity());
        folders.push("".into());
        depths.push(0);
        let mut name = String::new();
        for index in 1..wanted {
            name.clear();
            match STANDARD_FOLDERS.get(usize::try_from(index - 1).unwrap_or(usize::MAX)) {
                Some(standard) => {
                    name.push_str(standard);
                    depths.push(1);
                }
                None => {
                    let parent = rng.index(folders.len());
                    let depth = match (folders.get(parent), depths.get(parent)) {
                        (Some(parent), Some(&depth)) if depth > 0 && depth < plan.folders.depth => {
                            name.push_str(parent);
                            depth + 1
                        }
                        _ => 1,
                    };
                    let _ = write!(name, ".Folder{index}");
                    depths.push(depth);
                }
            }
            folders.push(name.as_str().into());
        }
        let base = plan.messages.draw(&mut rng);
        Mail {
            folders,
            base,
            per_step: base.div_ceil(STEP_SHARE),
        }
    }

    pub fn total(&self, epoch: u32) -> u64 {
        self.base
            .saturating_add(self.per_step.saturating_mul(epoch.into()))
    }

    fn created(&self, index: u64) -> u64 {
        match index.checked_sub(self.base) {
            Some(extra) => extra / self.per_step.max(1) + 1,
            None => 0,
        }
    }

    pub fn messages<'a>(
        &'a self,
        plan: &'a Plan,
        account: &'a Account,
    ) -> impl Iterator<Item = Message> + 'a {
        (0..self.total(plan.epoch)).map(move |index| self.message(plan, account, index))
    }

    fn message(&self, plan: &Plan, account: &Account, index: u64) -> Message {
        let mut rng = Rng::new(plan.seed, Stream::Message, &[account.ordinal, index]);
        let folders = self.folders.len();
        let mut folder = if rng.below(100) < INBOX_PERCENT {
            0
        } else {
            rng.index(folders)
        };
        let mut flags = 0;
        for (percent, flag) in [
            (SEEN_PERCENT, FLAG_SEEN),
            (FLAGGED_PERCENT, FLAG_FLAGGED),
            (ANSWERED_PERCENT, FLAG_ANSWERED),
        ] {
            if rng.below(100) < percent {
                flags |= flag;
            }
        }
        let size = plan.size.draw(&mut rng);
        let created = self.created(index);
        let offset = i64::try_from(rng.below(SPAN_SECS)).unwrap_or(0);
        let unix = match created {
            0 => BASE_TIME + offset,
            step => {
                BASE_TIME
                    + i64::try_from(SPAN_SECS).unwrap_or(0)
                    + i64::try_from(step).unwrap_or(0) * STEP_SECS
                    + offset % STEP_SECS
            }
        };
        let attachment = size >= ATTACH_MIN && rng.chance(plan.attachments);
        let unicode = rng.chance(plan.unicode);
        let sender = rng.below(SENDERS);
        for step in created + 1..=u64::from(plan.epoch) {
            let mut change = Rng::new(plan.seed, Stream::Epoch, &[account.ordinal, index, step]);
            if change.below(100) < MOVE_PERCENT {
                folder = change.index(folders);
            }
            if change.below(100) < FLAG_PERCENT {
                flags ^= FLAG_SEEN;
            }
        }
        Message {
            index,
            folder,
            flags,
            size,
            unix,
            attachment,
            unicode,
            sender,
        }
    }
}

impl Message {
    pub fn file_name(&self, account: &Account, out: &mut String) {
        out.clear();
        let _ = write!(
            out,
            "{}.M{}A{}.synthetic:2,",
            self.unix, self.index, account.ordinal
        );
        out.extend(
            FLAG_LETTERS
                .iter()
                .filter(|(flag, _)| self.flags & flag != 0)
                .map(|(_, letter)| *letter),
        );
    }

    pub fn render(&self, plan: &Plan, account: &Account, scratch: &mut Vec<u8>, out: &mut Vec<u8>) {
        out.clear();
        let mut rng = Rng::new(
            plan.seed,
            Stream::Message,
            &[account.ordinal, self.index, 1],
        );
        let _ = write!(
            out,
            "Return-Path: <sender{0}@external{1}.example>\n\
             Message-ID: <m{2}.a{3}.s{4}@synthetic.test>\n\
             Date: ",
            self.sender,
            self.sender % 7,
            self.index,
            account.ordinal,
            plan.seed,
        );
        if let Ok(date) = OffsetDateTime::from_unix_timestamp(self.unix) {
            let _ = date.format_into(out, &Rfc2822);
        }
        let _ = write!(
            out,
            "\nFrom: Sender {0} <sender{0}@external{1}.example>\n\
             To: <{2}>\n\
             Subject: ",
            self.sender,
            self.sender % 7,
            account.address
        );
        if self.unicode {
            let subject = rng.pick(UNICODE_SUBJECTS).copied().unwrap_or_default();
            out.extend_from_slice(b"=?UTF-8?B?");
            STANDARD.encode_append(subject, out);
            out.extend_from_slice(b"?=");
        } else {
            out.extend_from_slice(rng.pick(SUBJECTS).copied().unwrap_or_default().as_bytes());
        }
        out.extend_from_slice(b"\nMIME-Version: 1.0\n");
        let size = usize::try_from(self.size).unwrap_or(usize::MAX);
        if !self.attachment {
            out.extend_from_slice(
                b"Content-Type: text/plain; charset=utf-8\nContent-Transfer-Encoding: 8bit\n\n",
            );
            let room = size.saturating_sub(out.len());
            self.filler(&mut rng, room, out);
            return;
        }
        let _ = write!(
            out,
            "Content-Type: multipart/mixed; boundary=\"b{0}\"\n\n\
             --b{0}\n\
             Content-Type: text/plain; charset=utf-8\n\
             Content-Transfer-Encoding: 8bit\n\n",
            self.index
        );
        scratch.clear();
        let _ = write!(
            scratch,
            "\n--b{0}\n\
             Content-Type: application/octet-stream; name=\"file{0}.bin\"\n\
             Content-Disposition: attachment; filename=\"file{0}.bin\"\n\
             Content-Transfer-Encoding: base64\n\n",
            self.index
        );
        let budget = size.saturating_sub(out.len() + scratch.len() + 32);
        let text = usize::try_from(ATTACH_TEXT).unwrap_or(0).min(budget);
        let encoded = budget.saturating_sub(text);
        let lines = encoded / (BASE64_LINE / 3 * 4 + 1);
        let mut chunk = [0u8; BASE64_LINE];
        for _ in 0..lines {
            rng.fill(&mut chunk);
            STANDARD.encode_append(chunk, scratch);
            scratch.push(b'\n');
        }
        let _ = writeln!(scratch, "--b{}--", self.index);
        let room = size.saturating_sub(out.len() + scratch.len());
        self.filler(&mut rng, room, out);
        out.extend_from_slice(scratch);
    }

    fn filler(&self, rng: &mut Rng, room: usize, out: &mut Vec<u8>) {
        let end = out.len() + room;
        let mut line = 0;
        while out.len() < end {
            let word = if self.unicode && rng.below(4) == 0 {
                rng.pick(UNICODE_WORDS)
            } else {
                rng.pick(WORDS)
            }
            .copied()
            .unwrap_or_default();
            let left = end - out.len();
            if word.len() + 1 > left {
                out.resize(end - 1, b'x');
                out.push(b'\n');
                break;
            }
            out.extend_from_slice(word.as_bytes());
            line += word.len() + 1;
            if line >= LINE_WIDTH {
                out.push(b'\n');
                line = 0;
            } else {
                out.push(b' ');
            }
        }
    }
}
