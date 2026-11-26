/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use serde_json::{Value, json};

use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::jmap::http::JmapClient;
use crate::jmap::request::Request;
use crate::jmap::session::Session;

#[derive(Debug, Clone)]
pub enum AccountSelector {
    Id(String),
    Name(String),
}

const PRINCIPALS_URN: &str = "urn:ietf:params:jmap:principals";
const STATUS_BAD_REQUEST: u16 = 400;

impl AccountSelector {
    pub fn resolve(&self, session: &Session, client: &JmapClient) -> Result<String, Error> {
        match self {
            AccountSelector::Id(id) => Ok(id.clone()),
            AccountSelector::Name(name) => match session
                .accounts
                .iter()
                .find(|(_, account)| account.name == *name)
            {
                Some((id, _)) => Ok(id.clone()),
                None => AccountSelector::resolve_via_principal(name, session, client),
            },
        }
    }

    fn resolve_via_principal(
        name: &str,
        session: &Session,
        client: &JmapClient,
    ) -> Result<String, Error> {
        if !session.capabilities.contains_key(PRINCIPALS_URN) {
            return Err(AccountSelector::unsupported_principals(name, session));
        }

        let mut req = Request::new();
        req.call(
            "Principal/query",
            json!({ "filter": { "name": name } }),
            "q",
        );
        req.call(
            "Principal/get",
            json!({
                "#ids": { "resultOf": "q", "name": "Principal/query", "path": "/ids" },
                "properties": ["id", "name", "accounts"]
            }),
            "g",
        );
        let resp = match req.send(client, &session.api_url) {
            Ok(resp) => resp,
            Err(JmapError::HttpStatus {
                status: STATUS_BAD_REQUEST,
                body,
            }) if body.contains("unknownCapability") => {
                return Err(AccountSelector::unsupported_principals(name, session));
            }
            Err(e) => {
                return Err(Error::Account(format!(
                    "principal resolution request failed: {e}"
                )));
            }
        };

        let account_error = |e: JmapError| Error::Account(e.to_string());
        resp.by_call_id("q")
            .and_then(|query| query.check_error())
            .map_err(account_error)?;
        let get = resp.by_call_id("g").map_err(account_error)?;
        get.check_error().map_err(account_error)?;

        let list = get
            .args
            .get("list")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Account("Principal/get returned no list".to_owned()))?;

        let mut matches = list
            .iter()
            .filter(|p| p.get("name").and_then(Value::as_str) == Some(name));
        match (matches.next(), matches.next()) {
            (None, _) => Err(Error::Account(format!(
                "the server has no account named '{name}'; check the name, or create the account (and its domain) on the server first"
            ))),
            (Some(only), None) => Principal(only).account_id(name),
            (Some(first), Some(second)) => {
                let mut ids = String::new();
                for (i, id) in [first, second]
                    .into_iter()
                    .chain(matches)
                    .filter_map(|p| p.get("id").and_then(Value::as_str))
                    .enumerate()
                {
                    if i > 0 {
                        ids.push_str(", ");
                    }
                    ids.push_str(id);
                }
                Err(Error::Account(format!(
                    "account name '{name}' is ambiguous; candidate principals: {ids}"
                )))
            }
        }
    }

    fn unsupported_principals(name: &str, session: &Session) -> Error {
        let mut available = String::new();
        for (id, account) in &session.accounts {
            if !available.is_empty() {
                available.push_str(", ");
            }
            let _ = write!(available, "{} ({id})", account.name);
        }
        if available.is_empty() {
            available.push_str("(none)");
        }
        Error::Account(format!(
            "account name '{name}' is not enumerated in this session and the source server does not \
             support '{PRINCIPALS_URN}', which is required to resolve an account by name from an \
             administrator session. Accounts visible to these credentials: {available}. Pass \
             --account-id <id> to use an account id verbatim (no principals lookup is performed), \
             authenticate directly as the target user, or import over IMAP instead."
        ))
    }
}

struct Principal<'a>(&'a Value);

impl Principal<'_> {
    fn account_id(&self, name: &str) -> Result<String, Error> {
        if let Some(accounts) = self.0.get("accounts").and_then(Value::as_object) {
            let mut keys = accounts.keys();
            if let (Some(only), None) = (keys.next(), keys.next()) {
                return Ok(only.clone());
            }
            let named = accounts
                .iter()
                .find(|(_, account)| account.get("name").and_then(Value::as_str) == Some(name));
            if let Some((id, _)) = named {
                return Ok(id.clone());
            }
        }
        self.0
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::Account(format!(
                    "principal for '{name}' has no resolvable data account id"
                ))
            })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/jmap/account/tests.rs"]
mod tests;
