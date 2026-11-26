/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use smallvec::SmallVec;

pub const MAX_NAMESERVERS: usize = 3;
const DEFAULT_TIMEOUT_SECS: u64 = 5;
const MAX_TIMEOUT_SECS: u64 = 30;
const DEFAULT_ATTEMPTS: u8 = 2;
const MAX_ATTEMPTS: u8 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvConf {
    pub nameservers: SmallVec<[IpAddr; MAX_NAMESERVERS]>,
    pub timeout: Duration,
    pub attempts: u8,
}

#[derive(Clone, Copy)]
enum Keyword {
    Nameserver,
    Options,
}

#[derive(Clone, Copy)]
enum Setting {
    Timeout,
    Attempts,
}

impl Default for ResolvConf {
    fn default() -> ResolvConf {
        ResolvConf {
            nameservers: SmallVec::new(),
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            attempts: DEFAULT_ATTEMPTS,
        }
    }
}

impl ResolvConf {
    pub fn parse(text: &str) -> ResolvConf {
        let mut conf = ResolvConf::default();
        for line in text.lines() {
            let mut words = line.split_ascii_whitespace();
            let Some(keyword) = words.next() else {
                continue;
            };
            match hashify::map!(keyword.as_bytes(), Keyword,
                "nameserver" => Keyword::Nameserver,
                "options" => Keyword::Options,
            ) {
                Some(Keyword::Nameserver) => {
                    if conf.nameservers.len() < MAX_NAMESERVERS
                        && let Some(address) = words.next().and_then(|word| word.parse().ok())
                    {
                        conf.nameservers.push(address);
                    }
                }
                Some(Keyword::Options) => words.for_each(|word| conf.option(word)),
                None => {}
            }
        }
        if conf.nameservers.is_empty() {
            conf.nameservers.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
        }
        conf
    }

    fn option(&mut self, word: &str) {
        let Some((name, value)) = word.split_once(':') else {
            return;
        };
        let Some(setting) = hashify::map!(name.as_bytes(), Setting,
            "timeout" => Setting::Timeout,
            "attempts" => Setting::Attempts,
        ) else {
            return;
        };
        let Ok(value) = value.parse::<u64>() else {
            return;
        };
        match setting {
            Setting::Timeout => {
                self.timeout = Duration::from_secs(value.clamp(1, MAX_TIMEOUT_SECS));
            }
            Setting::Attempts => {
                self.attempts = u8::try_from(value)
                    .unwrap_or(MAX_ATTEMPTS)
                    .clamp(1, MAX_ATTEMPTS);
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/connect/src/detect/dns/resolv/tests.rs"]
mod tests;
