/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use vandelay_stalwart::provision::desired::EmailAddress;

use crate::model::Loss;

pub(super) struct RefusedLogin<'a> {
    address: &'a EmailAddress,
    symbol: char,
}

impl<'a> RefusedLogin<'a> {
    pub(super) fn of(address: &'a EmailAddress) -> Option<RefusedLogin<'a>> {
        let symbol = address
            .as_str()
            .chars()
            .find(|&symbol| !in_username_chars(symbol))?;
        Some(RefusedLogin { address, symbol })
    }

    pub(super) fn loss(&self) -> Loss {
        Loss::item(format_args!("{self}"))
    }
}

impl fmt::Display for RefusedLogin<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "mailcow mailbox {} has {:?} in its address, which mailcow's Dovecot does not accept in a login name, so nothing can sign in to it, the master user included: its mail and Sieve scripts are not migrated",
            self.address, self.symbol
        )
    }
}

fn in_username_chars(symbol: char) -> bool {
    symbol.is_ascii_alphanumeric() || matches!(symbol, '.' | '-' | '_' | '@')
}
