/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde_json::{Map, Value, json};

use super::NAME;
use crate::archive::LocalId;
use crate::archive::rows::StoredMailRule;
use crate::error::Error;
use crate::export::target::Maps;
use crate::rules::indexed;
use crate::types::ObjectType;

pub(super) const TRASH: &str = "trash";
pub(super) const JUNK: &str = "junk";
const TYPE: &str = "@type";
const POSITION: &str = "position";
const IS_ENABLED: &str = "isEnabled";
const CONDITIONS: &str = "conditions";
const EXCEPTIONS: &str = "exceptions";
const ACTIONS: &str = "actions";
const MATCH_ALL: &str = "matchAll";
const MATCH_ANY: &str = "matchAny";
const MATCH_NONE: &str = "matchNone";
const ONLY_WHEN_AWAY: &str = "onlyWhenAway";
const STOP_PROCESSING: &str = "stopProcessing";
const LOCAL_MAILBOX_ID: &str = "localMailboxId";
const KEYWORDS: &str = "keywords";
const ADDRESSES: &str = "addresses";
const KEEP_COPY: &str = "keepCopy";
const SIZE_OVER: &str = "SizeOver";
const SIZE_UNDER: &str = "SizeUnder";
const LEVEL: &str = "level";
const MOVE_TO: &str = "moveTo";
const COPY_TO: &str = "copyTo";
const ADD_KEYWORDS: &str = "addKeywords";
const REMOVE_KEYWORDS: &str = "removeKeywords";
const REDIRECT: &str = "redirect";
const SET_IMPORTANCE: &str = "setImportance";
const DISCARD: &str = "discard";
const SEEN: &str = "$seen";
const FLAGGED: &str = "$flagged";

#[derive(Debug, thiserror::Error)]
pub(super) enum RuleError {
    #[error("the stored rule is not a JSON object: {0}")]
    Json(#[from] serde_json::Error),
    #[error("an action names a mailbox by an invalid local id")]
    BadMailboxId,
    #[error("its mailbox {0} is not mapped in this run (export mailboxes too)")]
    MailboxMissing(LocalId),
    #[error("it moves messages to the {0} mailbox, which the target does not have")]
    RoleMissing(&'static str),
    #[error(transparent)]
    Target(#[from] Error),
    #[error("{0} is not an index-keyed object")]
    ListNotMap(&'static str),
    #[error("it has no actions")]
    NoActions,
    #[error("it has an action the target cannot take: {0}")]
    UnknownAction(Box<str>),
    #[error("it has a malformed action: {0}")]
    MalformedAction(&'static str),
    #[error("it both adds and removes the keyword {0}")]
    KeywordConflict(Box<str>),
    #[error("its message size range cannot be expressed with the target's conditions")]
    SizeRange,
}

pub(super) struct RuleShape<'m, F> {
    maps: &'m Maps,
    trash: Role<'m>,
    junk: Role<'m>,
    lookup: F,
}

enum Role<'m> {
    Mapped(&'m str),
    Unchecked,
    Target(Option<String>),
}

#[derive(Default)]
struct Groups {
    all: Vec<Value>,
    any: Vec<Value>,
    none: Vec<Value>,
}

#[derive(Default)]
struct ActionSet {
    move_to: Map<String, Value>,
    copy_to: Map<String, Value>,
    add: Map<String, Value>,
    remove: Map<String, Value>,
    redirect: Option<(Map<String, Value>, bool)>,
    importance: Option<Value>,
    discard: bool,
}

#[derive(Clone, Copy)]
struct SizeRange {
    min: Option<u64>,
    max: Option<u64>,
}

impl<'m, F> RuleShape<'m, F>
where
    F: FnMut(&'static str) -> Result<Option<String>, Error>,
{
    pub(super) fn new(
        maps: &'m Maps,
        trash: Option<LocalId>,
        junk: Option<LocalId>,
        lookup: F,
    ) -> Self {
        RuleShape {
            maps,
            trash: Role::new(maps, trash),
            junk: Role::new(maps, junk),
            lookup,
        }
    }

    pub(super) fn wire(&mut self, stored: &StoredMailRule) -> Result<Value, RuleError> {
        let mut rule: Map<String, Value> = serde_json::from_str(&stored.rule)?;
        let conditions = list(&mut rule, CONDITIONS)?;
        let exceptions = list(&mut rule, EXCEPTIONS)?;
        let actions = list(&mut rule, ACTIONS)?;
        let flag =
            |key: &str, default: bool| rule.get(key).and_then(Value::as_bool).unwrap_or(default);
        let stop = flag(STOP_PROCESSING, false);
        let any_of = !flag(MATCH_ALL, true);
        let mut groups = Groups::default();
        if flag(ONLY_WHEN_AWAY, false) {
            groups.all.push(json!({ TYPE: "IsAway" }));
        }
        for condition in conditions.into_values() {
            groups.condition(condition, any_of)?;
        }
        for exception in exceptions.into_values() {
            groups.exception(exception)?;
        }
        let mut set = ActionSet::default();
        for action in actions.into_values() {
            self.take(&mut set, action)?;
        }
        let mut wire = Map::with_capacity(5);
        wire.insert(NAME.to_owned(), Value::String(stored.name.clone()));
        wire.insert(POSITION.to_owned(), Value::from(stored.position));
        wire.insert(IS_ENABLED.to_owned(), Value::Bool(flag(IS_ENABLED, true)));
        wire.insert(CONDITIONS.to_owned(), groups.wire());
        wire.insert(ACTIONS.to_owned(), set.wire(stop)?);
        Ok(Value::Object(wire))
    }

    fn take(&mut self, set: &mut ActionSet, action: Value) -> Result<(), RuleError> {
        let Value::Object(mut action) = action else {
            return Err(RuleError::MalformedAction("a value that is not an object"));
        };
        let kind = match action.remove(TYPE) {
            Some(Value::String(kind)) => kind,
            _ => return Err(RuleError::MalformedAction("an action without @type")),
        };
        hashify::fnc_map!(kind.as_bytes(),
            "MoveTo" => {
                let target = self.mailbox(&action)?;
                set.move_to.insert(target.to_owned(), Value::Bool(true));
            },
            "CopyTo" => {
                let target = self.mailbox(&action)?;
                set.copy_to.insert(target.to_owned(), Value::Bool(true));
            },
            "MoveToTrash" => {
                let target = self.trash.target(TRASH, &mut self.lookup)?;
                set.move_to.insert(target.to_owned(), Value::Bool(true));
            },
            "MoveToJunk" => {
                let target = self.junk.target(JUNK, &mut self.lookup)?;
                set.move_to.insert(target.to_owned(), Value::Bool(true));
            },
            "Discard" => set.discard = true,
            "MarkAsRead" => {
                set.add.insert(SEEN.to_owned(), Value::Bool(true));
            },
            "MarkAsFlagged" => {
                set.add.insert(FLAGGED.to_owned(), Value::Bool(true));
            },
            "ClearFlag" => {
                set.remove.insert(FLAGGED.to_owned(), Value::Bool(true));
            },
            "AddKeywords" => set.add.extend(keywords(&mut action)?),
            "RemoveKeywords" => set.remove.extend(keywords(&mut action)?),
            "Redirect" => {
                let keep_copy = action.get(KEEP_COPY).and_then(Value::as_bool).unwrap_or(true);
                let addresses = match action.remove(ADDRESSES) {
                    Some(Value::Object(addresses)) => addresses,
                    _ => Map::new(),
                };
                match &mut set.redirect {
                    Some((merged, keep)) => {
                        merged.extend(addresses);
                        *keep |= keep_copy;
                    }
                    None => set.redirect = Some((addresses, keep_copy)),
                }
            },
            "SetImportance" => {
                set.importance = action.remove(LEVEL).filter(|level| !level.is_null());
            },
            _ => return Err(RuleError::UnknownAction(kind.into_boxed_str())),
        );
        Ok(())
    }

    fn mailbox(&self, action: &Map<String, Value>) -> Result<&'m str, RuleError> {
        let local = action
            .get(LOCAL_MAILBOX_ID)
            .and_then(Value::as_i64)
            .map(LocalId::from_raw)
            .ok_or(RuleError::BadMailboxId)?;
        self.maps
            .get(ObjectType::Mailbox, local)
            .map(|id| id.0.as_str())
            .ok_or(RuleError::MailboxMissing(local))
    }
}

impl<'m> Role<'m> {
    fn new(maps: &'m Maps, local: Option<LocalId>) -> Self {
        match local.and_then(|local| maps.get(ObjectType::Mailbox, local)) {
            Some(id) => Role::Mapped(id.0.as_str()),
            None => Role::Unchecked,
        }
    }

    fn target(
        &mut self,
        role: &'static str,
        lookup: &mut impl FnMut(&'static str) -> Result<Option<String>, Error>,
    ) -> Result<&str, RuleError> {
        if let Role::Unchecked = self {
            *self = Role::Target(lookup(role)?);
        }
        match self {
            Role::Mapped(id) => Ok(id),
            Role::Target(Some(id)) => Ok(id),
            Role::Unchecked | Role::Target(None) => Err(RuleError::RoleMissing(role)),
        }
    }
}

fn keywords(action: &mut Map<String, Value>) -> Result<Map<String, Value>, RuleError> {
    match action.remove(KEYWORDS) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(keywords)) => Ok(keywords),
        Some(_) => Err(RuleError::MalformedAction(
            "keywords that are not an object",
        )),
    }
}

fn list(rule: &mut Map<String, Value>, key: &'static str) -> Result<Map<String, Value>, RuleError> {
    match rule.remove(key) {
        None => Ok(Map::new()),
        Some(Value::Object(list)) => Ok(list),
        Some(_) => Err(RuleError::ListNotMap(key)),
    }
}

fn size(kind: &str, kilobytes: u64) -> Value {
    json!({ TYPE: kind, "kilobytes": kilobytes })
}

impl SizeRange {
    fn of(condition: &Value) -> Result<Option<SizeRange>, RuleError> {
        if condition.get(TYPE).and_then(Value::as_str) != Some("SizeBetween") {
            return Ok(None);
        }
        let bound = |key: &str| condition.get(key).and_then(Value::as_u64);
        let range = SizeRange {
            min: bound("minKilobytes").filter(|min| *min > 0),
            max: bound("maxKilobytes"),
        };
        match range.max {
            Some(0) => Err(RuleError::SizeRange),
            _ => Ok(Some(range)),
        }
    }
}

impl Groups {
    fn condition(&mut self, condition: Value, any_of: bool) -> Result<(), RuleError> {
        let group = if any_of { &mut self.any } else { &mut self.all };
        let Some(range) = SizeRange::of(&condition)? else {
            group.push(condition);
            return Ok(());
        };
        match (range.min, range.max) {
            (Some(_), Some(_)) | (None, None) if any_of => return Err(RuleError::SizeRange),
            (min, max) => {
                group.extend(min.map(|min| size(SIZE_OVER, min)));
                group.extend(max.map(|max| size(SIZE_UNDER, max)));
            }
        }
        Ok(())
    }

    fn exception(&mut self, exception: Value) -> Result<(), RuleError> {
        let Some(range) = SizeRange::of(&exception)? else {
            self.none.push(exception);
            return Ok(());
        };
        match (range.min, range.max) {
            (Some(min), None) => self.none.push(size(SIZE_OVER, min)),
            (None, Some(max)) => self.none.push(size(SIZE_UNDER, max)),
            (Some(min), Some(max)) if self.any.is_empty() => {
                self.any.push(size(SIZE_UNDER, min));
                self.any.push(size(SIZE_OVER, max));
            }
            _ => return Err(RuleError::SizeRange),
        }
        Ok(())
    }

    fn wire(self) -> Value {
        json!({
            MATCH_ALL: indexed(self.all.into_iter()),
            MATCH_ANY: indexed(self.any.into_iter()),
            MATCH_NONE: indexed(self.none.into_iter()),
        })
    }
}

impl ActionSet {
    fn is_empty(&self) -> bool {
        self.move_to.is_empty()
            && self.copy_to.is_empty()
            && self.add.is_empty()
            && self.remove.is_empty()
            && self.redirect.is_none()
            && self.importance.is_none()
            && !self.discard
    }

    fn wire(self, stop: bool) -> Result<Value, RuleError> {
        if self.is_empty() && !stop {
            return Err(RuleError::NoActions);
        }
        if self
            .redirect
            .as_ref()
            .is_some_and(|(addresses, _)| addresses.is_empty())
        {
            return Err(RuleError::MalformedAction("a redirect without addresses"));
        }
        if let Some(keyword) = self.add.keys().find(|added| {
            self.remove
                .keys()
                .any(|removed| removed.eq_ignore_ascii_case(added))
        }) {
            return Err(RuleError::KeywordConflict(keyword.as_str().into()));
        }
        let mut wire = Map::with_capacity(8);
        for (key, set) in [
            (MOVE_TO, self.move_to),
            (COPY_TO, self.copy_to),
            (ADD_KEYWORDS, self.add),
            (REMOVE_KEYWORDS, self.remove),
        ] {
            if !set.is_empty() {
                wire.insert(key.to_owned(), Value::Object(set));
            }
        }
        if let Some((addresses, keep_copy)) = self.redirect {
            wire.insert(
                REDIRECT.to_owned(),
                json!({ ADDRESSES: addresses, KEEP_COPY: keep_copy }),
            );
        }
        if let Some(level) = self.importance {
            wire.insert(SET_IMPORTANCE.to_owned(), level);
        }
        if self.discard {
            wire.insert(DISCARD.to_owned(), Value::Bool(true));
        }
        wire.insert(STOP_PROCESSING.to_owned(), Value::Bool(stop));
        Ok(Value::Object(wire))
    }
}
