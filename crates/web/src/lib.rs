/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod app;
pub mod args;
pub mod assets;
pub mod auth;
pub mod config;
pub mod cookie;
pub mod destination;
pub mod error;
pub mod events;
pub mod guard;
pub mod projects;
pub mod render;
pub mod routes;
pub mod server;
pub mod session;
pub mod tls;

pub use self::app::run;
pub use self::args::ServeArgs;
pub use self::error::WebError;
