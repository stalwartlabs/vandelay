/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::net::Ipv6Addr;
use std::num::NonZeroU16;
use std::str::FromStr;
use std::time::Duration;

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};

use super::PlanValueError;

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
const UNITS: [(u64, char); 4] = [(DAY, 'd'), (HOUR, 'h'), (MINUTE, 'm'), (1, 's')];

macro_rules! string_serde {
    ($($ty:ty),+) => {
        $(
            impl ::serde::Serialize for $ty {
                fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    serializer.collect_str(self)
                }
            }

            impl<'de> ::serde::Deserialize<'de> for $ty {
                fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<$ty, D::Error> {
                    <String as ::serde::Deserialize>::deserialize(deserializer)?
                        .parse()
                        .map_err(<D::Error as ::serde::de::Error>::custom)
                }
            }
        )+
    };
}

pub(super) use string_serde;

macro_rules! keyword_enum {
    ($name:ident, $error:ident, default $default:ident, $($variant:ident => $text:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($variant),+
        }

        impl Default for $name {
            fn default() -> $name {
                $name::$default
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = $crate::plan::PlanValueError;

            fn from_str(s: &str) -> Result<$name, $crate::plan::PlanValueError> {
                hashify::map!(s.as_bytes(), $name, $($text => $name::$variant),+)
                    .copied()
                    .ok_or_else(|| $crate::plan::PlanValueError::$error(s.into()))
            }
        }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

pub(super) use keyword_enum;

string_serde!(Span, HostPort);

#[derive(Debug, Clone, Copy, Default)]
pub struct Retired(bool);

impl Retired {
    pub const fn is_set(self) -> bool {
        self.0
    }
}

impl PartialEq for Retired {
    fn eq(&self, _: &Retired) -> bool {
        true
    }
}

impl Eq for Retired {}

impl<'de> Deserialize<'de> for Retired {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Retired, D::Error> {
        IgnoredAny::deserialize(deserializer).map(|_| Retired(true))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Span(Duration);

impl Span {
    pub const MAX: Span = Span::from_secs(3650 * 86_400);

    pub const fn from_secs(secs: u64) -> Span {
        Span(Duration::from_secs(secs))
    }

    pub const fn duration(self) -> Duration {
        self.0
    }

    pub const fn secs(self) -> u64 {
        self.0.as_secs()
    }
}

impl FromStr for Span {
    type Err = PlanValueError;

    fn from_str(s: &str) -> Result<Span, PlanValueError> {
        let invalid = || PlanValueError::Span(s.into());
        let (digits, unit) = match s.chars().next_back() {
            Some(unit) if unit.is_ascii_alphabetic() => {
                (s.strip_suffix(unit).unwrap_or_default(), unit)
            }
            _ => (s, 's'),
        };
        let scale = UNITS
            .iter()
            .find(|(_, name)| *name == unit)
            .map(|(scale, _)| *scale)
            .ok_or_else(invalid)?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let count: u64 = digits.parse().map_err(|_| invalid())?;
        count
            .checked_mul(scale)
            .map(Span::from_secs)
            .filter(|span| *span <= Span::MAX)
            .ok_or_else(invalid)
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.secs();
        let (scale, unit) = UNITS
            .iter()
            .copied()
            .find(|(scale, _)| secs != 0 && secs.is_multiple_of(*scale))
            .unwrap_or((1, 's'));
        write!(f, "{}{unit}", secs / scale)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostPort {
    host: Box<str>,
    port: u16,
}

impl HostPort {
    pub fn new(host: &str, port: u16) -> Result<HostPort, PlanValueError> {
        if host.is_empty()
            || port == 0
            || host.bytes().any(|b| {
                b.is_ascii_whitespace() || matches!(b, b'/' | b'?' | b'#' | b'@' | b'[' | b']')
            })
            || (host.contains(':') && host.parse::<Ipv6Addr>().is_err())
        {
            return Err(PlanValueError::HostPort(host.into()));
        }
        Ok(HostPort {
            host: host.into(),
            port,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl FromStr for HostPort {
    type Err = PlanValueError;

    fn from_str(s: &str) -> Result<HostPort, PlanValueError> {
        let invalid = || PlanValueError::HostPort(s.into());
        let (host, port) = s.rsplit_once(':').ok_or_else(invalid)?;
        let port: u16 = port.parse().map_err(|_| invalid())?;
        let bare = match host.strip_prefix('[') {
            Some(inner) => inner.strip_suffix(']').ok_or_else(invalid)?,
            None if host.contains(':') => return Err(invalid()),
            None => host,
        };
        HostPort::new(bare, port).map_err(|_| invalid())
    }
}

impl fmt::Display for HostPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

pub(super) const fn nonzero(value: u16) -> NonZeroU16 {
    match NonZeroU16::new(value) {
        Some(value) => value,
        None => NonZeroU16::MIN,
    }
}

pub(super) mod address {
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};
    use vandelay_stalwart::provision::desired::EmailAddress;

    pub fn serialize<S: Serializer>(
        address: &EmailAddress,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(address.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<EmailAddress, D::Error> {
        EmailAddress::parse(&String::deserialize(deserializer)?).map_err(D::Error::custom)
    }

    pub mod option {
        use serde::{Deserialize, Deserializer, Serializer};
        use vandelay_stalwart::provision::desired::EmailAddress;

        pub fn serialize<S: Serializer>(
            address: &Option<EmailAddress>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            match address {
                Some(address) => super::serialize(address, serializer),
                None => serializer.serialize_none(),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<EmailAddress>, D::Error> {
            #[derive(Deserialize)]
            struct Wrapped(#[serde(with = "super")] EmailAddress);
            Ok(Option::<Wrapped>::deserialize(deserializer)?.map(|Wrapped(address)| address))
        }
    }
}

pub(super) mod domain {
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};
    use vandelay_stalwart::provision::desired::DomainName;

    pub fn serialize<S: Serializer>(domain: &DomainName, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(domain.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<DomainName, D::Error> {
        DomainName::parse(&String::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}
