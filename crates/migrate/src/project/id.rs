/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use aws_lc_rs::rand;
use encodify::base32::STANDARD_NO_PAD;
use serde::{Deserialize, Serialize};

use super::ProjectError;

const ID_BYTES: usize = 16;
const ID_LEN: usize = STANDARD_NO_PAD.encoded_len(ID_BYTES);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProjectId(Box<str>);

impl ProjectId {
    pub fn generate() -> Result<ProjectId, ProjectError> {
        let mut bytes = [0u8; ID_BYTES];
        rand::fill(&mut bytes).map_err(|_| ProjectError::Random)?;
        let mut id = STANDARD_NO_PAD.encode(bytes);
        id.make_ascii_lowercase();
        Ok(ProjectId(id.into_boxed_str()))
    }

    pub fn parse(id: &str) -> Option<ProjectId> {
        (id.len() == ID_LEN
            && id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || matches!(byte, b'2'..=b'7')))
        .then(|| ProjectId(id.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ProjectId {
    type Error = &'static str;

    fn try_from(id: String) -> Result<ProjectId, Self::Error> {
        ProjectId::parse(&id).ok_or("invalid project id")
    }
}

impl From<ProjectId> for String {
    fn from(id: ProjectId) -> String {
        id.0.into_string()
    }
}
