/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::keymap::{code, ctrl, key, keys};
use ratatui::crossterm::event::KeyCode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalAction {
    Help,
    ToggleTheme,
    Back,
    Quit,
}

keys! { pub KEYS, pub HINTS: GlobalAction;
    "? F1" Help "help" "help" [key('?'), code(KeyCode::F(1))],
    "^t" ToggleTheme "theme: dark / light / 16 colours / mono" - [ctrl('t')],
    "esc" Back "back" - [code(KeyCode::Esc)],
    "q ^c" Quit "quit" - [key('q'), ctrl('c')],
}
