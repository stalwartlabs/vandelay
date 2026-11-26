/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, BufWriter, ErrorKind, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;

use crate::control::LocalControl;
use crate::control::frame::{
    FRAME_MAX, Frame, IDLE, Line, MAX_CONTROL_CLIENTS, MAX_PENDING_CLIENTS, PREAMBLE_DEADLINE,
    PREAMBLE_MAX, Preamble, ProofOut, READ_BUFFER, SubscribeFrame, Subscribed, Wait, push_line,
    read_line, write_lines,
};
use crate::flow::api::{Actor, ApiError, ApiErrorKind, Request, Response};
use crate::flow::msg::Msg;
use crate::project::ProjectError;
use crate::project::runner_file::ControlToken;

const ACCEPT_THREAD: &str = "control";
const CLIENT_THREAD: &str = "control-client";
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);
const WAKE_TIMEOUT: Duration = Duration::from_secs(1);
const CLOSE_DEADLINE: Duration = Duration::from_secs(5);
const PROBE: Duration = Duration::from_secs(1);
const PROBE_READ: Duration = Duration::from_millis(1);
const REQUEST_RESERVE: usize = 4;
const SUBSCRIPTION_SLOTS: usize = MAX_CONTROL_CLIENTS - REQUEST_RESERVE;

#[derive(Debug)]
pub(crate) struct Listener {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    in_flight: Arc<InFlight>,
    thread: JoinHandle<()>,
}

#[derive(Debug, Default)]
struct InFlight {
    count: Mutex<usize>,
    idle: Condvar,
}

struct Unwritten<'a>(&'a InFlight);

impl InFlight {
    fn lock(&self) -> MutexGuard<'_, usize> {
        self.count.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(&self) -> Unwritten<'_> {
        *self.lock() += 1;
        Unwritten(self)
    }

    fn wait(&self, limit: Duration) {
        let _ = self
            .idle
            .wait_timeout_while(self.lock(), limit, |count| *count > 0);
    }
}

impl Drop for Unwritten<'_> {
    fn drop(&mut self) {
        let mut count = self.0.lock();
        *count -= 1;
        if *count == 0 {
            self.0.idle.notify_all();
        }
    }
}

struct Shared {
    token: ControlToken,
    control: LocalControl,
    in_flight: Arc<InFlight>,
    clients: AtomicUsize,
    pending: Mutex<VecDeque<(u64, TcpStream)>>,
}

struct Pending {
    shared: Arc<Shared>,
    id: u64,
}

impl Pending {
    fn wait(shared: &Arc<Shared>, id: u64, stream: TcpStream) -> Pending {
        let mut pending = shared
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pending.len() >= MAX_PENDING_CLIENTS
            && let Some((_, oldest)) = pending.pop_front()
        {
            let _ = oldest.shutdown(Shutdown::Both);
        }
        pending.push_back((id, stream));
        Pending {
            shared: Arc::clone(shared),
            id,
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.shared
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(id, _)| *id != self.id);
    }
}

struct ClientSlot(Arc<Shared>);

impl ClientSlot {
    fn take(shared: &Arc<Shared>, limit: usize) -> Option<ClientSlot> {
        shared
            .clients
            .try_update(Ordering::AcqRel, Ordering::Acquire, |open| {
                (open < limit).then_some(open + 1)
            })
            .ok()
            .map(|_| ClientSlot(Arc::clone(shared)))
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Listener {
    pub fn bind() -> Result<(TcpListener, SocketAddr), ProjectError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(spawn_error)?;
        let addr = listener.local_addr().map_err(spawn_error)?;
        Ok((listener, addr))
    }

    pub fn spawn(
        listener: TcpListener,
        addr: SocketAddr,
        token: ControlToken,
        control: LocalControl,
    ) -> Result<Listener, ProjectError> {
        let stop = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new(InFlight::default());
        let shared = Arc::new(Shared {
            token,
            control,
            in_flight: Arc::clone(&in_flight),
            clients: AtomicUsize::new(0),
            pending: Mutex::new(VecDeque::with_capacity(MAX_PENDING_CLIENTS)),
        });
        let stopping = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name(ACCEPT_THREAD.into())
            .spawn(move || accept(&listener, &shared, &stopping))
            .map_err(spawn_error)?;
        Ok(Listener {
            addr,
            stop,
            in_flight,
            thread,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn close(self) {
        self.stop.store(true, Ordering::Release);
        if TcpStream::connect_timeout(&self.addr, WAKE_TIMEOUT).is_ok() {
            let _ = self.thread.join();
        }
        self.in_flight.wait(CLOSE_DEADLINE);
    }
}

fn spawn_error(source: io::Error) -> ProjectError {
    ProjectError::Spawn {
        what: ACCEPT_THREAD,
        source,
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>, stop: &AtomicBool) {
    let mut next_id = 0u64;
    for stream in listener.incoming() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let Ok(stream) = stream else {
            thread::sleep(ACCEPT_BACKOFF);
            continue;
        };
        let Ok(watched) = stream.try_clone() else {
            continue;
        };
        next_id = next_id.wrapping_add(1);
        let pending = Pending::wait(shared, next_id, watched);
        let _ = thread::Builder::new()
            .name(CLIENT_THREAD.into())
            .spawn(move || serve(stream, pending));
    }
}

fn serve(mut stream: TcpStream, pending: Pending) {
    let shared = Arc::clone(&pending.shared);
    let _ = stream.set_nodelay(true);
    if stream.set_write_timeout(Some(IDLE)).is_err() {
        return;
    }
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(READ_BUFFER, read_half);
    let mut line = Vec::new();
    let deadline = Wait::Until(Instant::now() + PREAMBLE_DEADLINE);
    let nonce = match read_line(&mut reader, PREAMBLE_MAX, deadline, &mut line) {
        Ok(Line::Complete) => Preamble::admit(&line, &shared.token),
        _ => None,
    };
    let Some(nonce) = nonce else {
        return;
    };
    let mut out = Vec::new();
    let proof = ProofOut {
        proof: shared.token.prove(&nonce),
    };
    if push_line(&mut out, &proof).is_err() || write_lines(&mut stream, &out).is_err() {
        return;
    }
    let Some(first) = next_frame(&mut reader, &mut line) else {
        return;
    };
    drop(pending);
    match first {
        Frame::Request { actor, request } => {
            let Some(_slot) = ClientSlot::take(&shared, MAX_CONTROL_CLIENTS) else {
                busy(&mut stream, out);
                return;
            };
            requests(reader, stream, &shared, actor, request);
        }
        Frame::Subscribe(subscribe) => {
            let Some(_slot) = ClientSlot::take(&shared, SUBSCRIPTION_SLOTS) else {
                return;
            };
            events(reader, stream, &shared, subscribe);
        }
    }
}

fn busy(stream: &mut TcpStream, mut out: Vec<u8>) {
    out.clear();
    let response = Response::Error(Box::new(ApiError::new(
        ApiErrorKind::Busy,
        Msg::ErrorBusy,
        Box::default(),
    )));
    if push_line(&mut out, &response).is_ok() {
        let _ = write_lines(stream, &out);
    }
}

fn next_frame(reader: &mut BufReader<TcpStream>, line: &mut Vec<u8>) -> Option<Frame> {
    match read_line(reader, FRAME_MAX, Wait::Idle(IDLE), line) {
        Ok(Line::Complete) => Frame::parse(line),
        Ok(Line::Closed | Line::TooLong) | Err(_) => None,
    }
}

fn requests(
    mut reader: BufReader<TcpStream>,
    mut stream: TcpStream,
    shared: &Shared,
    mut actor: Actor,
    mut request: Request,
) {
    let mut line = Vec::new();
    let mut out = Vec::new();
    loop {
        let unwritten = shared.in_flight.enter();
        let Ok(response) = shared.control.request(&actor, request) else {
            return;
        };
        out.clear();
        if push_line(&mut out, &response).is_err() || write_lines(&mut stream, &out).is_err() {
            return;
        }
        drop(unwritten);
        match next_frame(&mut reader, &mut line) {
            Some(Frame::Request {
                actor: next_actor,
                request: next_request,
            }) => {
                actor = next_actor;
                request = next_request;
            }
            Some(Frame::Subscribe(_)) | None => return,
        }
    }
}

fn events(
    mut reader: BufReader<TcpStream>,
    stream: TcpStream,
    shared: &Shared,
    SubscribeFrame { filter, after }: SubscribeFrame,
) {
    let _unwritten = shared.in_flight.enter();
    let Ok(subscription) = shared.control.subscribe(filter, after) else {
        return;
    };
    if reader.get_ref().set_read_timeout(Some(PROBE_READ)).is_err() {
        return;
    }
    let mut writer = BufWriter::with_capacity(READ_BUFFER, stream);
    if serde_json::to_writer(&mut writer, &Subscribed::at(subscription.seq())).is_err()
        || writer.write_all(b"\n").is_err()
        || writer.flush().is_err()
    {
        return;
    }
    let events = subscription.events();
    loop {
        match events.recv_timeout(PROBE) {
            Ok(event) => {
                if serde_json::to_writer(&mut writer, &event).is_err()
                    || writer.write_all(b"\n").is_err()
                {
                    return;
                }
                if events.is_empty() && writer.flush().is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if !client_waiting(&mut reader) {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = writer.flush();
                return;
            }
        }
    }
}

fn client_waiting(reader: &mut BufReader<TcpStream>) -> bool {
    match reader.fill_buf() {
        Ok(_) => false,
        Err(error) => matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/runner/listen/tests.rs"]
mod tests;
