/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::signal;
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use zeroize::Zeroizing;

use crate::args::{EXPOSURE, ServeArgs};
use crate::assets::Assets;
use crate::auth::OneTimeToken;
use crate::config::Config;
use crate::cookie::Transport;
use crate::error::WebError;
use crate::events::streams::Streams;
use crate::projects::Projects;
use crate::routes;
use crate::server;
use crate::session::{Lifetimes, Sessions};
use crate::tls::Tls;

const LOCALHOST: &str = "localhost";

#[derive(Debug)]
pub struct App {
    pub config: Config,
    pub transport: Transport,
    pub sessions: Sessions,
    pub token: OneTimeToken,
    pub assets: Assets,
    pub projects: Projects,
    pub login_gate: tokio::sync::Mutex<()>,
    pub closing: watch::Sender<bool>,
    pub streams: Streams,
}

impl App {
    pub fn new(config: Config, token: OneTimeToken, lifetimes: Lifetimes) -> App {
        let transport = match config.tls {
            Some(_) => Transport::Tls,
            None => Transport::Plain,
        };
        App {
            projects: Projects::new(config.served.clone()),
            config,
            transport,
            sessions: Sessions::new(lifetimes),
            token,
            assets: Assets::new(),
            login_gate: tokio::sync::Mutex::new(()),
            closing: watch::Sender::new(false),
            streams: Streams::default(),
        }
    }

    pub fn base_url(&self) -> &str {
        match &self.config.public {
            Some(url) => url.as_str().trim_end_matches('/'),
            None => self
                .config
                .origins
                .first()
                .map_or("", |allowed| &allowed.origin),
        }
    }
}

pub fn run(args: ServeArgs) -> Result<(), WebError> {
    let config = Config::from_args(args)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(WebError::Runtime)?;
    let served = runtime.block_on(serve(config));
    runtime.shutdown_background();
    served
}

pub async fn serve(config: Config) -> Result<(), WebError> {
    let tls = config
        .tls
        .as_ref()
        .map(|source| Tls::load(source, names(&config)))
        .transpose()?;
    let bind = config.bind;
    let tcp = TcpListener::bind(bind)
        .await
        .map_err(|source| WebError::Bind { addr: bind, source })?;
    let local = tcp
        .local_addr()
        .map_err(|source| WebError::Bind { addr: bind, source })?;
    let config = config.bound(local)?;
    let (token, text) = OneTimeToken::generate()?;
    let app = Arc::new(App::new(config, token, Lifetimes::default()));
    announce(&app, local, &text, tls.as_ref());
    drop(text);
    let router = routes::router(app.clone());
    let acceptor = tls.map(|tls| TlsAcceptor::from(tls.config));
    let closing = app.clone();
    let signalled = async move {
        shutdown().await;
        closing.closing.send_replace(true);
    };
    server::serve(tcp, acceptor, router, signalled).await;
    let runners = app.projects.halt();
    if runners.is_empty() {
        return Ok(());
    }
    eprintln!(
        "draining {} project runner(s); interrupt again to exit at once",
        runners.len()
    );
    let drained = tokio::task::spawn_blocking(move || {
        for runner in runners {
            let _ = runner.join();
        }
    });
    tokio::select! {
        _ = drained => {}
        () = shutdown() => {}
    }
    Ok(())
}

fn names(config: &Config) -> Vec<String> {
    let mut names = Vec::with_capacity(3);
    names.push(LOCALHOST.to_owned());
    if !config.bind.ip().is_unspecified() {
        names.push(config.bind.ip().to_string());
    }
    if let Some(host) = config.public.as_ref().and_then(|url| url.host_str()) {
        names.push(
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
        );
    }
    names
}

fn announce(app: &App, local: SocketAddr, token: &Zeroizing<String>, tls: Option<&Tls>) {
    eprintln!("vandelay web UI listening on {local}");
    eprintln!("{EXPOSURE}");
    eprintln!("sign in: {}/login#token={}", app.base_url(), token.as_str());
    eprintln!("one-time token: {}", token.as_str());
    if let Some(fingerprint) = tls.and_then(|tls| tls.generated.as_deref()) {
        eprintln!("self-signed TLS certificate, SHA-256 fingerprint: {fingerprint}");
    }
}

async fn shutdown() {
    let interrupt = async {
        let _ = signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}
