/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs::File;
use std::io::{self, Read};
use std::iter;
use std::path::Path;
use std::str;

use ::csv::{ByteRecord, ReaderBuilder};
use memchr::{memchr, memchr_iter, memchr2_iter, memmem};
use smallvec::SmallVec;
use vandelay_stalwart::provision::desired::EmailAddress;
use vandelay_stalwart::wire::account::ResourceKind;

use crate::error::ConnectError;
use crate::model::{Domain, Principal, PrincipalKind};
use crate::plan::SecretRef;

pub const MAX_BYTES: usize = 64 << 20;
pub const MAX_ROWS: usize = 200_000;
pub const MAX_FIELD: usize = 4096;
pub const MAX_ALIASES: usize = 256;
const COMMENT: u8 = b'#';
const IGNORED_COLUMN: &str = "an ignored column";
const HEADER: &str = "the header";

macro_rules! columns {
    ($($variant:ident => $name:literal,)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Column {
            $($variant,)+
        }

        impl Column {
            pub const ALL: &'static [Column] = &[$(Column::$variant,)+];

            pub const fn name(self) -> &'static str {
                match self {
                    $(Column::$variant => $name,)+
                }
            }

            fn parse(name: &[u8]) -> Option<Column> {
                hashify::map_ignore_case!(name, Column, $($name => Column::$variant,)+).copied()
            }
        }
    };
}

columns! {
    Address => "address",
    Target => "target",
    Kind => "kind",
    Login => "login",
    Password => "password",
    Aliases => "aliases",
    DisplayName => "display_name",
    Quota => "quota",
}

impl Column {
    fn address(self, text: &str) -> Result<EmailAddress, RowError> {
        EmailAddress::parse(text).map_err(|_| RowError::Address {
            column: self.name(),
            value: text.into(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    User,
    Shared,
    Group,
    Room,
    Equipment,
}

impl RowKind {
    fn parse(value: &[u8]) -> Option<RowKind> {
        hashify::map_ignore_case!(value, RowKind,
            "user" => RowKind::User,
            "shared" => RowKind::Shared,
            "group" => RowKind::Group,
            "room" => RowKind::Room,
            "equipment" => RowKind::Equipment,
        )
        .copied()
    }

    fn principal_kind(self) -> PrincipalKind {
        match self {
            RowKind::User => PrincipalKind::User,
            RowKind::Shared => PrincipalKind::Shared,
            RowKind::Group => PrincipalKind::Group { has_mailbox: true },
            RowKind::Room => PrincipalKind::Resource {
                kind: ResourceKind::Room,
                capacity: None,
                booking: None,
            },
            RowKind::Equipment => PrincipalKind::Resource {
                kind: ResourceKind::Equipment,
                capacity: None,
                booking: None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    pub line: u64,
    pub address: EmailAddress,
    pub target: Option<EmailAddress>,
    pub kind: RowKind,
    pub login: Option<Box<str>>,
    pub password: Option<SecretRef>,
    pub aliases: SmallVec<[EmailAddress; 2]>,
    pub display_name: Option<Box<str>>,
    pub quota: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CsvError {
    #[error("the CSV file is larger than {MAX_BYTES} bytes")]
    TooLarge,
    #[error("the CSV file has more than {MAX_ROWS} rows")]
    TooManyRows,
    #[error("the CSV file has no header line")]
    NoHeader,
    #[error("unknown column {0:?} in the header")]
    UnknownColumn(Box<str>),
    #[error("column {0} appears twice in the header")]
    DuplicateColumn(&'static str),
    #[error("the header has no address column")]
    NoAddress,
    #[error("line {line}: {detail}")]
    Row { line: u64, detail: RowError },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RowError {
    #[error("malformed CSV ({0})")]
    Syntax(Box<str>),
    #[error("{0} is not valid UTF-8")]
    Utf8(&'static str),
    #[error("{0} contains a control character (an unbalanced quote?)")]
    Control(&'static str),
    #[error("{0} is longer than {MAX_FIELD} bytes")]
    FieldTooLong(&'static str),
    #[error("{0} fields, more than the header has")]
    ExtraFields(usize),
    #[error("the address is empty")]
    MissingAddress,
    #[error("{column} {value:?} is not an email address")]
    Address {
        column: &'static str,
        value: Box<str>,
    },
    #[error("unknown kind {0:?} (user, shared, group, room, equipment)")]
    Kind(Box<str>),
    #[error(
        "the password is not a secret reference (env:NAME, file:PATH or ask); clear-text passwords are not accepted"
    )]
    Password,
    #[error("quota {0:?} is not a number of bytes")]
    Quota(Box<str>),
    #[error("more than {MAX_ALIASES} aliases")]
    TooManyAliases,
    #[error("{0} is listed twice")]
    Duplicate(Box<str>),
    #[error("{0:?} has a source: or target: prefix; list plain source addresses")]
    Prefixed(Box<str>),
    #[error(
        "a # comment runs to the next LF and this file ends lines with CR alone; remove the comment or save with LF or CRLF line ends"
    )]
    CommentToCr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedAddress {
    pub line: u64,
    pub address: EmailAddress,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub rows: Vec<SelectedAddress>,
    pub target_column: bool,
}

impl AccountRow {
    pub fn login(&self) -> &str {
        self.login.as_deref().unwrap_or(self.address.as_str())
    }

    pub fn principal(&self) -> Principal {
        let mut login_forms = SmallVec::new();
        login_forms.push(self.address.as_str().into());
        if let Some(login) = self
            .login
            .as_deref()
            .filter(|l| *l != self.address.as_str())
        {
            login_forms.push(login.into());
        }
        Principal {
            target: self.target.clone(),
            display: self.display_name.clone(),
            aliases: self.aliases.clone(),
            login_forms,
            quota: self.quota,
            ..Principal::new(self.kind.principal_kind(), self.address.clone())
        }
    }

    pub fn read_file(path: &Path) -> Result<Vec<AccountRow>, ConnectError> {
        let mut rows =
            AccountRow::read(&read_capped(path)?).map_err(|error| ConnectError::Csv {
                path: path.to_owned(),
                error,
            })?;
        if let Some(dir) = path.parent() {
            for password in rows.iter_mut().filter_map(|row| row.password.as_mut()) {
                password.resolve_paths(dir);
            }
        }
        Ok(rows)
    }

    pub fn read(bytes: &[u8]) -> Result<Vec<AccountRow>, CsvError> {
        let (_, mut rows) = records(bytes, Header::parse, Header::row)?;
        rows.sort_unstable_by(|a, b| (&a.address, a.line).cmp(&(&b.address, b.line)));
        AccountRow::reject_duplicates(&rows)?;
        Ok(rows)
    }

    pub fn find<'r>(rows: &'r [AccountRow], address: &EmailAddress) -> Option<&'r AccountRow> {
        rows.binary_search_by(|row| row.address.cmp(address))
            .ok()
            .and_then(|index| rows.get(index))
    }

    pub fn domains(rows: &[AccountRow]) -> Vec<Domain> {
        Domain::from_names(
            rows.iter()
                .flat_map(|row| {
                    iter::once(&row.address)
                        .chain(&row.aliases)
                        .map(EmailAddress::domain)
                })
                .collect(),
        )
    }

    fn reject_duplicates(rows: &[AccountRow]) -> Result<(), CsvError> {
        match rows
            .windows(2)
            .filter_map(|pair| match pair {
                [first, second] if first.address == second.address => Some(second),
                _ => None,
            })
            .min_by_key(|row| row.line)
        {
            Some(row) => Err(CsvError::Row {
                line: row.line,
                detail: RowError::Duplicate(row.address.as_str().into()),
            }),
            None => Ok(()),
        }
    }
}

impl Selection {
    pub fn read_file(path: &Path) -> Result<Selection, ConnectError> {
        Selection::read(&read_capped(path)?).map_err(|error| ConnectError::Csv {
            path: path.to_owned(),
            error,
        })
    }

    pub fn read(bytes: &[u8]) -> Result<Selection, CsvError> {
        let (header, mut rows) = records(bytes, SelectionHeader::parse, SelectionHeader::row)?;
        rows.sort_unstable_by(|a, b| (&a.address, a.line).cmp(&(&b.address, b.line)));
        rows.dedup_by(|later, first| later.address == first.address);
        Ok(Selection {
            rows,
            target_column: header.target,
        })
    }
}

fn read_capped(path: &Path) -> Result<Vec<u8>, ConnectError> {
    let io = |error: io::Error| ConnectError::io(path, &error);
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(io)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    Ok(bytes)
}

fn records<H, R>(
    bytes: &[u8],
    header: impl FnOnce(&ByteRecord, u64) -> Result<H, CsvError>,
    row: impl Fn(&H, &ByteRecord, u64) -> Result<R, RowError>,
) -> Result<(H, Vec<R>), CsvError> {
    if bytes.len() > MAX_BYTES {
        return Err(CsvError::TooLarge);
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    reject_comment_to_cr(bytes)?;
    let mut reader = ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .comment(Some(COMMENT))
        .from_reader(bytes);
    let mut record = ByteRecord::new();
    let mut lines = LineCounter::new(bytes);
    let header = loop {
        match reader.read_byte_record(&mut record) {
            Ok(false) => return Err(CsvError::NoHeader),
            Ok(true) if is_blank(&record) => continue,
            Ok(true) => {
                let line = lines.record(record.position().map_or(0, |p| p.byte()));
                break header(&record, line)?;
            }
            Err(err) => return Err(syntax(&err, &mut lines)),
        }
    };
    let mut rows = Vec::new();
    loop {
        match reader.read_byte_record(&mut record) {
            Ok(false) => break,
            Ok(true) if is_blank(&record) => continue,
            Ok(true) => {
                if rows.len() == MAX_ROWS {
                    return Err(CsvError::TooManyRows);
                }
                let line = lines.record(record.position().map_or(0, |p| p.byte()));
                let parsed =
                    row(&header, &record, line).map_err(|detail| CsvError::Row { line, detail })?;
                rows.push(parsed);
            }
            Err(err) => return Err(syntax(&err, &mut lines)),
        }
    }
    Ok((header, rows))
}

struct LineCounter<'b> {
    bytes: &'b [u8],
    offset: usize,
    line: u64,
}

impl<'b> LineCounter<'b> {
    fn new(bytes: &'b [u8]) -> LineCounter<'b> {
        LineCounter {
            bytes,
            offset: 0,
            line: 1,
        }
    }

    fn at(&mut self, byte: u64) -> u64 {
        let target = usize::try_from(byte)
            .unwrap_or(usize::MAX)
            .min(self.bytes.len());
        if let Some(skipped) = self.bytes.get(self.offset..target) {
            let following = self.bytes.get(target..).unwrap_or_default();
            self.line += line_breaks(skipped, following);
            self.offset = target;
        }
        self.line
    }

    fn record(&mut self, byte: u64) -> u64 {
        self.at(byte);
        while let Some(rest) = self.bytes.get(self.offset..) {
            let skip = match rest {
                [b'\r', b'\n', ..] => 2,
                [b'\n' | b'\r', ..] => 1,
                [COMMENT, ..] => memchr(b'\n', rest).map_or(rest.len(), |end| end + 1),
                _ => break,
            };
            self.offset += skip;
            self.line += 1;
        }
        self.line
    }
}

fn line_breaks(bytes: &[u8], following: &[u8]) -> u64 {
    let split_crlf = bytes.ends_with(b"\r") && following.starts_with(b"\n");
    let breaks = memchr_iter(b'\n', bytes).count() + memchr_iter(b'\r', bytes).count()
        - memmem::find_iter(bytes, b"\r\n").count()
        - usize::from(split_crlf);
    breaks as u64
}

fn syntax(err: &::csv::Error, lines: &mut LineCounter<'_>) -> CsvError {
    let line = lines.at(err.position().map_or(0, |p| p.byte()));
    CsvError::Row {
        line,
        detail: RowError::Syntax(err.to_string().into()),
    }
}

fn is_blank(record: &ByteRecord) -> bool {
    record.iter().all(|field| trimmed(field).is_empty())
}

fn trimmed(mut field: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = field {
        field = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = field {
        field = rest;
    }
    field
}

fn reject_comment_to_cr(bytes: &[u8]) -> Result<(), CsvError> {
    let mut line = 1;
    let mut start = 0;
    for end in memchr2_iter(b'\r', b'\n', bytes) {
        let terminator = bytes.get(end..).unwrap_or_default();
        let crlf = terminator.starts_with(b"\r\n");
        if !crlf && terminator.starts_with(b"\r") && bytes.get(start) == Some(&COMMENT) {
            return Err(CsvError::Row {
                line,
                detail: RowError::CommentToCr,
            });
        }
        if !crlf {
            line += 1;
        }
        start = end + 1;
    }
    Ok(())
}

struct Header {
    slots: SmallVec<[Column; 8]>,
}

impl Header {
    fn parse(record: &ByteRecord, line: u64) -> Result<Header, CsvError> {
        let mut slots = SmallVec::new();
        let mut present = [false; Column::ALL.len()];
        let width = record
            .iter()
            .rposition(|name| !trimmed(name).is_empty())
            .map_or(0, |last| last + 1);
        for name in record.iter().take(width) {
            let name = header_cell(name, line)?;
            let column = Column::parse(name)
                .ok_or_else(|| CsvError::UnknownColumn(String::from_utf8_lossy(name).into()))?;
            let seen = &mut present[column as usize];
            if *seen {
                return Err(CsvError::DuplicateColumn(column.name()));
            }
            *seen = true;
            slots.push(column);
        }
        if !present[Column::Address as usize] {
            return Err(CsvError::NoAddress);
        }
        Ok(Header { slots })
    }

    fn row(&self, record: &ByteRecord, line: u64) -> Result<AccountRow, RowError> {
        reject_extra_fields(record, self.slots.len())?;
        let mut row = RowBuilder::default();
        for (column, field) in self.slots.iter().zip(record) {
            let field = trimmed(field);
            if field.is_empty() {
                continue;
            }
            check_field(column.name(), field)?;
            let text = str::from_utf8(field).map_err(|_| RowError::Utf8(column.name()))?;
            row.set(*column, text)?;
        }
        row.build(line)
    }
}

fn header_cell(name: &[u8], line: u64) -> Result<&[u8], CsvError> {
    let name = trimmed(name);
    check_field(HEADER, name).map_err(|detail| CsvError::Row { line, detail })?;
    Ok(name)
}

fn reject_extra_fields(record: &ByteRecord, width: usize) -> Result<(), RowError> {
    if record
        .iter()
        .skip(width)
        .any(|field| !trimmed(field).is_empty())
    {
        return Err(RowError::ExtraFields(record.len()));
    }
    Ok(())
}

fn check_field(name: &'static str, field: &[u8]) -> Result<(), RowError> {
    if field.len() > MAX_FIELD {
        return Err(RowError::FieldTooLong(name));
    }
    if field.iter().any(u8::is_ascii_control) {
        return Err(RowError::Control(name));
    }
    Ok(())
}

struct SelectionHeader {
    address: usize,
    width: usize,
    target: bool,
}

impl SelectionHeader {
    fn parse(record: &ByteRecord, line: u64) -> Result<SelectionHeader, CsvError> {
        let mut address = None;
        let mut target = false;
        for (index, name) in record.iter().enumerate() {
            match Column::parse(header_cell(name, line)?) {
                Some(Column::Address) if address.is_some() => {
                    return Err(CsvError::DuplicateColumn(Column::Address.name()));
                }
                Some(Column::Address) => address = Some(index),
                Some(Column::Target) => target = true,
                _ => {}
            }
        }
        Ok(SelectionHeader {
            address: address.ok_or(CsvError::NoAddress)?,
            width: record.len(),
            target,
        })
    }

    fn row(&self, record: &ByteRecord, line: u64) -> Result<SelectedAddress, RowError> {
        reject_extra_fields(record, self.width)?;
        let mut address: &[u8] = &[];
        for (index, field) in record.iter().take(self.width).enumerate() {
            let field = trimmed(field);
            if index == self.address {
                check_field(Column::Address.name(), field)?;
                address = field;
            } else {
                check_field(IGNORED_COLUMN, field)?;
            }
        }
        if address.is_empty() {
            return Err(RowError::MissingAddress);
        }
        let text = str::from_utf8(address).map_err(|_| RowError::Utf8(Column::Address.name()))?;
        if text.split_once(':').is_some_and(|(prefix, _)| {
            hashify::set_ignore_case!(prefix.as_bytes(), "source", "target")
        }) {
            return Err(RowError::Prefixed(text.into()));
        }
        Ok(SelectedAddress {
            line,
            address: Column::Address.address(text)?,
        })
    }
}

#[derive(Default)]
struct RowBuilder {
    address: Option<EmailAddress>,
    typed_address: Option<Box<str>>,
    target: Option<EmailAddress>,
    kind: Option<RowKind>,
    login: Option<Box<str>>,
    password: Option<SecretRef>,
    aliases: SmallVec<[EmailAddress; 2]>,
    display_name: Option<Box<str>>,
    quota: Option<u64>,
}

impl RowBuilder {
    fn set(&mut self, column: Column, text: &str) -> Result<(), RowError> {
        match column {
            Column::Address => {
                let parsed = Column::Address.address(text)?;
                self.typed_address = (parsed.as_str() != text).then(|| text.into());
                self.address = Some(parsed);
            }
            Column::Target => self.target = Some(Column::Target.address(text)?),
            Column::Kind => {
                self.kind = Some(
                    RowKind::parse(text.as_bytes()).ok_or_else(|| RowError::Kind(text.into()))?,
                )
            }
            Column::Login => self.login = Some(text.into()),
            Column::Password => self.password = Some(text.parse().map_err(|_| RowError::Password)?),
            Column::Aliases => {
                for alias in text
                    .split(|c: char| c == ';' || c == ',' || c.is_whitespace())
                    .filter(|a| !a.is_empty())
                {
                    if self.aliases.len() == MAX_ALIASES {
                        return Err(RowError::TooManyAliases);
                    }
                    self.aliases.push(Column::Aliases.address(alias)?);
                }
            }
            Column::DisplayName => self.display_name = Some(text.into()),
            Column::Quota => {
                self.quota = Some(text.parse().map_err(|_| RowError::Quota(text.into()))?)
            }
        }
        Ok(())
    }

    fn build(self, line: u64) -> Result<AccountRow, RowError> {
        Ok(AccountRow {
            line,
            address: self.address.ok_or(RowError::MissingAddress)?,
            target: self.target,
            kind: self.kind.unwrap_or(RowKind::User),
            login: self.login.or(self.typed_address),
            password: self.password,
            aliases: self.aliases,
            display_name: self.display_name,
            quota: self.quota,
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/connect/src/csv/tests.rs"]
mod tests;
