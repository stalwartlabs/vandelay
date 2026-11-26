/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use vandelay_engine::logging::{LogLevel, Phase};
use vandelay_engine::sync::{SummaryType, TypeCounts};
use vandelay_engine::types::ObjectType;

const VACATION_RESPONSE: &str = "vacationresponse";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeKey(pub SummaryType);

impl TypeKey {
    pub const fn token(self) -> &'static str {
        match self.0 {
            SummaryType::Object(ty) => ty.token(),
            SummaryType::VacationResponse => VACATION_RESPONSE,
        }
    }
}

impl Serialize for TypeKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.token())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectKey(pub ObjectType);

impl Serialize for ObjectKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.token())
    }
}

impl<'de> Deserialize<'de> for ObjectKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<ObjectKey, D::Error> {
        String::deserialize(deserializer)?
            .parse::<ObjectType>()
            .map(ObjectKey)
            .map_err(D::Error::custom)
    }
}

impl<'de> Deserialize<'de> for TypeKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<TypeKey, D::Error> {
        let token = String::deserialize(deserializer)?;
        if token == VACATION_RESPONSE {
            return Ok(TypeKey(SummaryType::VacationResponse));
        }
        token
            .parse::<ObjectType>()
            .map(|ty| TypeKey(SummaryType::Object(ty)))
            .map_err(D::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Phase", rename_all = "camelCase")]
pub enum PhaseDef {
    Connecting,
    Enumerating,
    Fetching,
    Committing,
    Matching,
    Uploading,
    Pruning,
    Done,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "LogLevel", rename_all = "camelCase")]
pub enum LogLevelDef {
    Info,
    Progress,
    Note,
    Notice,
    Warn,
    Error,
    Wire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseView {
    pub ty: TypeKey,
    #[serde(with = "PhaseDef")]
    pub phase: Phase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeCountsView {
    pub ty: TypeKey,
    pub counts: TypeCounts,
}
