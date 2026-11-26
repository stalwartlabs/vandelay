/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vandelay_connect::plan::resolve;
use vandelay_stalwart::provision::desired::EmailAddress;

use super::Plan;
use super::value::address;
use crate::flow::api::{OverrideEdit, OverrideKey};
use crate::flow::error::FieldError;
use crate::flow::value::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    #[serde(default)]
    pub all: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csv: Option<PathBuf>,
    #[serde(default = "enabled")]
    pub include_disabled: bool,
    #[serde(default = "enabled")]
    pub include_empty: bool,
    #[serde(
        default,
        with = "address::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub account: Option<EmailAddress>,
}

const fn enabled() -> bool {
    true
}

impl Default for Selection {
    fn default() -> Selection {
        Selection {
            all: false,
            csv: None,
            include_disabled: true,
            include_empty: true,
            account: None,
        }
    }
}

impl Selection {
    pub fn resolve_paths(&mut self, project_root: &Path) {
        if let Some(path) = &mut self.csv {
            resolve(project_root, path);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountOverride {
    #[serde(with = "address")]
    pub address: EmailAddress,
    #[serde(
        default,
        with = "address::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub target: Option<EmailAddress>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_forms: Vec<Box<str>>,
    #[serde(default, skip_serializing_if = "FolderFilter::is_empty")]
    pub folders: FolderFilter,
    #[serde(default)]
    pub temporary_password: bool,
    #[serde(default)]
    pub skip: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderFilter {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<Box<str>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<Box<str>>,
}

impl FolderFilter {
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{key}: {error}")]
pub struct OverrideError {
    pub key: OverrideKey,
    pub error: FieldError,
}

impl AccountOverride {
    pub fn new(address: EmailAddress) -> AccountOverride {
        AccountOverride {
            address,
            target: None,
            login_forms: Vec::new(),
            folders: FolderFilter::default(),
            temporary_password: false,
            skip: false,
        }
    }

    fn is_bare(&self) -> bool {
        self.target.is_none()
            && self.login_forms.is_empty()
            && self.folders.is_empty()
            && !self.temporary_password
            && !self.skip
    }

    pub(crate) fn effective_login_forms<E>(
        overrides: &[AccountOverride],
        address: &str,
        discovered: impl FnOnce() -> Result<Vec<Box<str>>, E>,
    ) -> Result<Vec<Box<str>>, E> {
        let mut forms = match overrides
            .iter()
            .find(|entry| entry.address.as_str() == address && !entry.login_forms.is_empty())
        {
            Some(entry) => entry.login_forms.clone(),
            None => discovered()?,
        };
        if !forms.iter().any(|form| **form == *address) {
            forms.insert(0, address.into());
        }
        Ok(forms)
    }

    pub fn set(&mut self, key: OverrideKey, value: &Value) -> Result<(), OverrideError> {
        let refuse = |error| OverrideError { key, error };
        let value = key.kind().accept(value.clone()).map_err(refuse)?;
        match key {
            OverrideKey::Target => {
                self.target = match &value {
                    Value::Absent => None,
                    value => Some(
                        value
                            .to_text()
                            .and_then(|text| {
                                EmailAddress::parse(&text).map_err(|_| FieldError::Email)
                            })
                            .map_err(refuse)?,
                    ),
                };
            }
            OverrideKey::LoginForms => self.login_forms = list(value).map_err(refuse)?,
            OverrideKey::FoldersInclude => self.folders.include = list(value).map_err(refuse)?,
            OverrideKey::FoldersExclude => self.folders.exclude = list(value).map_err(refuse)?,
            OverrideKey::TemporaryPassword => {
                self.temporary_password = flag(&value).map_err(refuse)?;
            }
            OverrideKey::Skip => self.skip = flag(&value).map_err(refuse)?,
        }
        Ok(())
    }

    pub fn get(&self, key: OverrideKey) -> Value {
        let list = |items: &Vec<Box<str>>| match items.is_empty() {
            true => Value::Absent,
            false => Value::list(items),
        };
        let flag = |set: bool| match set {
            true => Value::Bool(true),
            false => Value::Absent,
        };
        match key {
            OverrideKey::Target => self.target.as_ref().map_or(Value::Absent, Value::text),
            OverrideKey::LoginForms => list(&self.login_forms),
            OverrideKey::FoldersInclude => list(&self.folders.include),
            OverrideKey::FoldersExclude => list(&self.folders.exclude),
            OverrideKey::TemporaryPassword => flag(self.temporary_password),
            OverrideKey::Skip => flag(self.skip),
        }
    }
}

fn list(value: Value) -> Result<Vec<Box<str>>, FieldError> {
    match value {
        Value::Absent => Ok(Vec::new()),
        Value::List(items) => Ok(items.into_vec()),
        _ => Err(FieldError::WrongKind),
    }
}

fn flag(value: &Value) -> Result<bool, FieldError> {
    match value {
        Value::Absent => Ok(false),
        value => value.to_bool(),
    }
}

impl Plan {
    pub fn edit_override(
        &mut self,
        address: EmailAddress,
        edits: &[OverrideEdit],
    ) -> Result<(), OverrideError> {
        let existing = self
            .accounts
            .iter()
            .position(|entry| entry.address == address);
        let mut edited = match existing.and_then(|at| self.accounts.get(at)) {
            Some(entry) => entry.clone(),
            None => AccountOverride::new(address),
        };
        edits
            .iter()
            .try_for_each(|edit| edited.set(edit.key, &edit.value))?;
        match (existing, edited.is_bare()) {
            (Some(at), true) => {
                self.accounts.remove(at);
            }
            (Some(at), false) => {
                if let Some(entry) = self.accounts.get_mut(at) {
                    *entry = edited;
                }
            }
            (None, true) => {}
            (None, false) => self.accounts.push(edited),
        }
        Ok(())
    }
}
