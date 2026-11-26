/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::env::{self, VarError};
use std::io::{self, Write};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::error::Error;

pub const VARIABLE: &str = "VANDELAY_FAILPOINT";

macro_rules! failpoint_names {
    (crash: [$($crash:literal),* $(,)?], check: [$($check:literal),* $(,)?] $(,)?) => {
        pub const NAMES: &[&str] = &[$($crash),*];
        pub const CHECK_NAMES: &[&str] = &[$($check),*];

        impl Failpoints {
            pub fn is_known(name: &str) -> bool {
                hashify::set!(name.as_bytes(), $($crash,)* $($check),*)
            }
        }
    };
}

failpoint_names!(
    crash: ["export.after_chunk_before_mark"],
    check: ["import.dav.multiget_commit"],
);

#[derive(Debug, Clone, Default)]
pub struct Failpoints(Option<Arc<Armed>>);

#[derive(Debug)]
struct Armed {
    name: Box<str>,
    at: u32,
    hits: AtomicU32,
}

impl Failpoints {
    pub fn from_env(known: impl Fn(&str) -> bool) -> Result<Failpoints, Error> {
        match env::var(VARIABLE) {
            Ok(spec) if spec.is_empty() => Ok(Failpoints::default()),
            Ok(spec) => Failpoints::parse(&spec, &known),
            Err(VarError::NotPresent) => Ok(Failpoints::default()),
            Err(VarError::NotUnicode(_)) => Err(Error::Usage(format!("{VARIABLE} is not UTF-8"))),
        }
    }

    pub fn parse(spec: &str, known: &dyn Fn(&str) -> bool) -> Result<Failpoints, Error> {
        let (name, at) = match spec.split_once(':') {
            Some((name, count)) => (
                name,
                count
                    .parse::<u32>()
                    .ok()
                    .filter(|at| *at > 0)
                    .ok_or_else(|| {
                        Error::Usage(format!("{VARIABLE}: invalid hit count {count:?}"))
                    })?,
            ),
            None => (spec, 1),
        };
        if !known(name) {
            return Err(Error::Usage(format!(
                "{VARIABLE}: unknown failpoint {name:?}"
            )));
        }
        Ok(Failpoints(Some(Arc::new(Armed {
            name: name.into(),
            at,
            hits: AtomicU32::new(0),
        }))))
    }

    pub fn reached(&self, name: &str) -> bool {
        self.0.as_ref().is_some_and(|armed| {
            *armed.name == *name
                && armed.hits.fetch_add(1, Ordering::Relaxed).saturating_add(1) == armed.at
        })
    }

    pub fn check(&self, name: &str) -> Result<(), Error> {
        if self.reached(name) {
            return Err(Error::Partial(format!("failpoint hit {name}")));
        }
        Ok(())
    }

    pub fn hit(&self, name: &str) {
        if self.reached(name) {
            let _ = writeln!(io::stderr(), "failpoint hit {name}");
            process::abort();
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/engine/src/failpoint/tests.rs"]
mod tests;
