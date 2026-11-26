/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::convert::Infallible;
use std::fmt::{Display, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Bytes;
use futures_core::Stream;
use tokio::sync::mpsc::Receiver;

pub const KEEPALIVE: &[u8] = b": keepalive\n\n";

#[derive(Debug, Default)]
pub struct Frames {
    out: String,
    last_id: u64,
}

impl Frames {
    pub fn push(&mut self, seq: Option<u64>, event: impl Display, data: &str) {
        self.push_event(seq, &event, data);
    }

    fn push_event(&mut self, seq: Option<u64>, event: &dyn Display, data: &str) {
        if let Some(seq) = seq.filter(|seq| *seq > self.last_id) {
            self.last_id = seq;
            let _ = writeln!(self.out, "id: {seq}");
        }
        let _ = writeln!(self.out, "event: {event}");
        for line in data.split("\r\n").flat_map(|part| part.split(['\r', '\n'])) {
            let _ = writeln!(self.out, "data: {line}");
        }
        self.out.push('\n');
    }

    pub fn is_empty(&self) -> bool {
        self.out.is_empty()
    }

    pub fn take(&mut self) -> Bytes {
        Bytes::from(std::mem::take(&mut self.out))
    }
}

#[derive(Debug)]
pub struct Chunks(pub Receiver<Bytes>);

impl Stream for Chunks {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx).map(|chunk| chunk.map(Ok))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/web/src/events/frame/tests.rs"]
mod tests;
