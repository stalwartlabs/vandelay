/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use vandelay_migrate::control::{Control, EventFilter};

use crate::msg::Msg;

const POLL: Duration = Duration::from_millis(200);

pub struct Stream {
    stop: Arc<AtomicBool>,
    generation: u32,
}

pub struct Subscribe {
    pub control: Control,
    pub after: Option<u64>,
    pub generation: u32,
    pub stop: Arc<AtomicBool>,
}

impl Stream {
    pub fn new(control: Control, after: Option<u64>, generation: u32) -> (Stream, Subscribe) {
        let stop = Arc::new(AtomicBool::new(false));
        let subscribe = Subscribe {
            control,
            after,
            generation,
            stop: Arc::clone(&stop),
        };
        (Stream { stop, generation }, subscribe)
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Subscribe {
    pub fn spawn(self, tx: Sender<Msg>) -> io::Result<()> {
        thread::Builder::new()
            .name("tui-stream".into())
            .spawn(move || self.run(&tx))
            .map(drop)
    }

    fn run(self, tx: &Sender<Msg>) {
        let generation = self.generation;
        let subscription = match self.control.subscribe(EventFilter::default(), self.after) {
            Ok(subscription) => subscription,
            Err(_) => {
                if !self.stop.load(Ordering::Acquire) {
                    let _ = tx.send(Msg::StreamEnded(generation));
                }
                return;
            }
        };
        if self.stop.load(Ordering::Acquire)
            || tx
                .send(Msg::Subscribed(generation, subscription.seq()))
                .is_err()
        {
            return;
        }
        while !self.stop.load(Ordering::Acquire) {
            match subscription.events().recv_timeout(POLL) {
                Ok(event) => {
                    if self.stop.load(Ordering::Acquire)
                        || tx.send(Msg::Stream(generation, Box::new(event))).is_err()
                    {
                        return;
                    }
                }
                Err(error) if error.is_timeout() => {}
                Err(_) => {
                    if !self.stop.load(Ordering::Acquire) {
                        let _ = tx.send(Msg::StreamEnded(generation));
                    }
                    return;
                }
            }
        }
    }
}
