/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::plan::{Plan, Scope};

use crate::flow::error::FieldError;
use crate::flow::fields::FieldId;
use crate::flow::value::Value;
use crate::flow::view::Issue;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartDraft {
    pub scope: Option<Scope>,
}

impl StartDraft {
    pub fn from_plan(plan: &Plan) -> StartDraft {
        StartDraft {
            scope: Some(plan.scope),
        }
    }

    pub fn fill_defaults(&mut self) {}

    pub fn build_into(self, plan: &mut Plan) -> Result<(), FieldId> {
        match self.scope {
            Some(scope) if scope == plan.scope => Ok(()),
            _ => Err(FieldId::Scope),
        }
    }

    pub fn changes_scope(&self, plan: &Plan) -> bool {
        self.scope.is_some_and(|scope| scope != plan.scope)
    }

    pub fn check(_: &Plan, _: &mut Vec<Issue>) {}

    pub fn show_scope(scope: &Scope) -> Value {
        Value::Choice(scope.as_str().into())
    }

    pub fn parse_scope(value: &Value) -> Result<Scope, FieldError> {
        match value {
            Value::Choice(name) | Value::Text(name) => Scope::parse(name).ok_or(FieldError::Choice),
            _ => Err(FieldError::WrongKind),
        }
    }
}
