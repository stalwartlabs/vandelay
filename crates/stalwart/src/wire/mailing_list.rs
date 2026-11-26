/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};

use super::{EmailAlias, JmapId, List, Set, XObject};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailingList {
    #[serde(default, skip_serializing)]
    pub id: Option<JmapId>,
    pub name: Box<str>,
    pub domain_id: JmapId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "List::is_empty")]
    pub aliases: List<EmailAlias>,
    #[serde(default)]
    pub recipients: Set<Box<str>>,
    #[serde(default, skip_serializing)]
    pub email_address: Option<Box<str>>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MailingListFilter<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<&'a str>,
}

impl XObject for MailingList {
    const NAME: &'static str = "x:MailingList";
    type Filter<'a> = MailingListFilter<'a>;
}
