/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::io::BufReader;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};
use serde::Serialize;
use serde::de::DeserializeOwned;
use zeroize::Zeroizing;

use crate::flow::api::{ActionChoice, ActionOn, Actor, Request, Response};
use crate::flow::event::ApiEvent;
use crate::flow::id::ActionId;
use crate::project::lock::ProjectLock;
use crate::project::runner_file::{ControlNonce, ControlToken, RunnerInfo, RunnerKind};
use crate::project::{ProjectDir, ProjectError};
use crate::runner::Subscription;
use crate::runner::hub::SUBSCRIBER_CAPACITY;

use super::EventFilter;
use super::frame::{
    FRAME_MAX, Line, PREAMBLE_DEADLINE, PREAMBLE_MAX, PreambleOut, Proof, READ_BUFFER, Registered,
    RequestOut, StreamCloser, SubscribeFrame, SubscribeOut, Subscribed, Wait, push_line, read_line,
    write_lines,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const SUBSCRIPTION_THREAD: &str = "control-events";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteControl {
    addr: SocketAddr,
    token: ControlToken,
    pid: u32,
    mode: RunnerKind,
}

impl RemoteControl {
    pub(crate) fn new(info: &RunnerInfo) -> RemoteControl {
        RemoteControl {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, info.port)),
            token: info.token.clone(),
            pid: info.pid,
            mode: info.mode,
        }
    }

    pub fn connect(dir: &Path) -> Result<Option<RemoteControl>, ProjectError> {
        let dir = ProjectDir::new(dir);
        if !dir.runner_file().exists() || !ProjectLock::is_held(&dir)? {
            return Ok(None);
        }
        RunnerInfo::check_protocol(&dir)?;
        Ok(RunnerInfo::read(&dir)?.map(|info| RemoteControl::new(&info)))
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn mode(&self) -> RunnerKind {
        self.mode
    }

    pub fn request(&self, actor: &Actor, request: Request) -> Result<Response, ProjectError> {
        let (stream, mut reader) = self.open(&RequestOut {
            actor,
            request: &request,
        })?;
        let answer = first_line(&mut reader);
        let _ = stream.shutdown(Shutdown::Both);
        answer.map_err(|_| ProjectError::RunnerLost)
    }

    pub fn subscribe(
        &self,
        filter: EventFilter,
        after: Option<u64>,
    ) -> Result<Subscription, ProjectError> {
        let (stream, mut reader) = self.open(&SubscribeOut {
            subscribe: &SubscribeFrame { filter, after },
        })?;
        let Subscribed {
            subscribed: Registered { seq },
        } = first_line(&mut reader)?;
        let (tx, events) = bounded(SUBSCRIBER_CAPACITY);
        thread::Builder::new()
            .name(SUBSCRIPTION_THREAD.into())
            .spawn(move || forward(reader, &tx))
            .map_err(|source| ProjectError::Spawn {
                what: SUBSCRIPTION_THREAD,
                source,
            })?;
        Ok(Subscription::remote(events, seq, StreamCloser(stream)))
    }

    pub fn stop(&self) -> Result<(), ProjectError> {
        let actor = Actor::Cli {
            user: Box::default(),
            host: Box::default(),
        };
        self.request(
            &actor,
            Request::Action {
                action: ActionId::Stop,
                on: ActionOn::Project,
                choice: ActionChoice::None,
                confirm: None,
            },
        )
        .map(drop)
    }

    fn open(
        &self,
        frame: &impl Serialize,
    ) -> Result<(TcpStream, BufReader<TcpStream>), ProjectError> {
        let nonce = ControlNonce::generate()?;
        let mut stream = closed(TcpStream::connect_timeout(&self.addr, CONNECT_TIMEOUT))?;
        let _ = stream.set_nodelay(true);
        let mut out = Zeroizing::new(Vec::new());
        closed(push_line(&mut out, &PreambleOut::new(&self.token, &nonce)))?;
        closed(write_lines(&mut stream, &out))?;
        let mut reader = BufReader::with_capacity(READ_BUFFER, closed(stream.try_clone())?);
        let deadline = Wait::Until(Instant::now() + PREAMBLE_DEADLINE);
        let mut line = Vec::new();
        let proved = matches!(
            read_line(&mut reader, PREAMBLE_MAX, deadline, &mut line),
            Ok(Line::Complete)
        ) && Proof::proves(&line, &self.token, &nonce);
        if !proved {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(ProjectError::RunnerClosed);
        }
        out.clear();
        closed(push_line(&mut out, frame))?;
        closed(write_lines(&mut stream, &out))?;
        Ok((stream, reader))
    }
}

fn first_line<T: DeserializeOwned>(reader: &mut BufReader<TcpStream>) -> Result<T, ProjectError> {
    let mut line = Vec::new();
    match read_line(reader, FRAME_MAX, Wait::Forever, &mut line) {
        Ok(Line::Complete) => closed(serde_json::from_slice(&line)),
        Ok(Line::Closed | Line::TooLong) | Err(_) => Err(ProjectError::RunnerClosed),
    }
}

fn forward(mut reader: BufReader<TcpStream>, tx: &Sender<ApiEvent>) {
    let mut line = Vec::new();
    while let Ok(Line::Complete) = read_line(&mut reader, FRAME_MAX, Wait::Current, &mut line) {
        let Ok(event) = serde_json::from_slice::<ApiEvent>(&line) else {
            break;
        };
        if tx.send(event).is_err() {
            break;
        }
    }
    let _ = reader.get_ref().shutdown(Shutdown::Both);
}

fn closed<T, E>(result: Result<T, E>) -> Result<T, ProjectError> {
    result.map_err(|_| ProjectError::RunnerClosed)
}
