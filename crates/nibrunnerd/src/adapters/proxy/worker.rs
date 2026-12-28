mod client;
pub mod process;
mod wire;

pub use client::{HttpWorkerClient, SuspensionLease};

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use protocol::AppId;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;

use self::wire::{Reply, Request, CONTROL_TIMEOUT};
use super::http_log::HttpRequestLog;
use super::listener::HttpListener;
use super::router::RouterSuspensionLease;
use super::{router, RouteTable, Router};
use crate::config::HostConfig;
use crate::domain::metrics::HostMetrics;

struct SocketPath(PathBuf);

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

enum Listening {
    Waiting,
    Serving(std::net::TcpListener),
    Draining,
}

enum PendingControl {
    Suspension { _lease: RouterSuspensionLease },
    Idle(AppId),
}

struct Worker {
    router: Arc<Router>,
    metrics: Arc<HostMetrics>,
    tls: Option<tokio_rustls::TlsAcceptor>,
    address: std::net::SocketAddr,
    listener: Mutex<Listening>,
    stop: Notify,
    drained: Notify,
}

impl Worker {
    async fn attach(self: &Arc<Self>, mut stream: BufReader<UnixStream>) -> io::Result<()> {
        let mut state = self.listener.lock().await;
        if !matches!(*state, Listening::Waiting) {
            return wire::write(
                stream.get_mut(),
                &Reply::Failed("the HTTP worker already received its listener".into()),
            )
            .await;
        }
        wire::write(stream.get_mut(), &Reply::Ready).await?;
        let (mut stream, listener) = wire::receive_listener(stream.into_inner()).await?;
        let address = listener.local_addr()?;
        if address.ip() != self.address.ip() || (self.address.port() != 0 && address != self.address) {
            return wire::write(
                &mut stream,
                &Reply::Failed("the listener does not match the worker's configuration".into()),
            )
            .await;
        }
        self.serve_listener(&mut state, listener)?;
        wire::write(&mut stream, &Reply::Ready).await
    }

    fn serve_listener(
        self: &Arc<Self>,
        state: &mut Listening,
        listener: std::net::TcpListener,
    ) -> io::Result<()> {
        let serving = HttpListener::from_listener(
            self.router.clone(),
            tokio::net::TcpListener::from_std(listener)?,
            self.tls.clone(),
        )?;
        *state = Listening::Serving(serving.duplicate_listener()?);
        let worker = self.clone();
        tokio::spawn(async move {
            if let Err(error) = serving.serve(worker.stop.notified()).await {
                tracing::error!(%error, "the HTTP worker listener stopped unexpectedly");
            }
            *worker.listener.lock().await = Listening::Draining;
            worker.drained.notify_one();
        });
        Ok(())
    }

    async fn export(&self, mut stream: BufReader<UnixStream>) -> io::Result<()> {
        let listener = {
            let state = self.listener.lock().await;
            match &*state {
                Listening::Serving(listener) => Some(listener.try_clone()?),
                _ => None,
            }
        };
        let Some(listener) = listener else {
            return wire::write(stream.get_mut(), &Reply::Failed(wire::NOT_LISTENING.into())).await;
        };
        wire::write(stream.get_mut(), &Reply::Ready).await?;
        if stream.read_u8().await? != wire::DESCRIPTOR_READY {
            return Err(io::ErrorKind::InvalidData.into());
        }
        wire::send_listener(stream.into_inner(), listener).await?;
        Ok(())
    }

    async fn answer(
        self: &Arc<Self>,
        stream: UnixStream,
    ) -> io::Result<Option<(BufReader<UnixStream>, PendingControl)>> {
        let mut stream = BufReader::new(stream);
        let request = match wire::read::<Request>(&mut stream).await {
            Ok(request) => request,
            Err(_) => {
                wire::write(stream.get_mut(), &Reply::Failed(wire::INVALID_REQUEST.into())).await?;
                return Ok(None);
            }
        };
        match request {
            Request::Bind => {
                let mut state = self.listener.lock().await;
                let result = if matches!(*state, Listening::Waiting) {
                    tokio::net::TcpListener::bind(self.address)
                        .await
                        .and_then(|listener| self.serve_listener(&mut state, listener.into_std()?))
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "this worker already has a listener",
                    ))
                };
                if let Err(error) = result {
                    wire::write(stream.get_mut(), &Reply::Failed(error.to_string())).await?;
                    return Ok(None);
                }
            }
            Request::Attach => return self.attach(stream).await.map(|()| None),
            Request::Export => return self.export(stream).await.map(|()| None),
            Request::Routes(routes) => self.router.apply(RouteTable::from_targets(&routes)).await,
            Request::Close(app_id) => self.router.close_connections_to(&app_id).await,
            Request::Discard(app_id) => {
                self.router.discard_http_log(&app_id).await;
                self.metrics.forget(&app_id);
            }
            Request::Active => {
                wire::write(
                    stream.get_mut(),
                    &Reply::Active(self.metrics.proxy.open_requests()),
                )
                .await?;
                return Ok(None);
            }
            Request::Metrics => {
                wire::write(stream.get_mut(), &Reply::Metrics(self.metrics.proxy.snapshot())).await?;
                return Ok(None);
            }
            Request::PrepareSuspension(app_id) => {
                let Some(lease) = self.router.prepare_suspension(&app_id) else {
                    wire::write(stream.get_mut(), &Reply::SuspensionBusy).await?;
                    return Ok(None);
                };
                self.router.close_connections_to(&app_id).await;
                let reply = Reply::SuspensionPrepared {
                    last_completed_request_ms: lease.last_completed_request_ms(),
                };
                wire::write(stream.get_mut(), &reply).await?;
                return Ok(Some((stream, PendingControl::Suspension { _lease: lease })));
            }
            Request::WaitUntilIdle(app_id) => {
                wire::write(stream.get_mut(), &Reply::Ready).await?;
                return Ok(Some((stream, PendingControl::Idle(app_id))));
            }
            Request::Drain => {
                let previous = std::mem::replace(&mut *self.listener.lock().await, Listening::Draining);
                match previous {
                    Listening::Waiting => self.drained.notify_one(),
                    Listening::Serving(_) => self.stop.notify_one(),
                    Listening::Draining => {}
                }
            }
        }
        wire::write(stream.get_mut(), &Reply::Ready).await?;
        Ok(None)
    }
}

async fn wait_for_disconnect(stream: &mut BufReader<UnixStream>) -> io::Result<()> {
    if stream.read(&mut [0]).await? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

async fn finish_control(
    worker: &Worker,
    mut stream: BufReader<UnixStream>,
    pending: PendingControl,
) -> io::Result<()> {
    match pending {
        PendingControl::Suspension { _lease } => wait_for_disconnect(&mut stream).await,
        PendingControl::Idle(app_id) => {
            tokio::select! {
                disconnected = wait_for_disconnect(&mut stream) => disconnected,
                () = worker.metrics.proxy.wait_until_idle(&app_id) => {
                    wire::write(stream.get_mut(), &Reply::Ready).await
                }
            }
        }
    }
}

pub async fn serve(config: HostConfig, path: PathBuf) -> io::Result<()> {
    let directory = config.runtime_dir.join("http");
    if path.parent() != Some(directory.as_path()) || path.file_name().is_none() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let http = config.proxy.http.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
    let tls = http
        .tls
        .as_ref()
        .map(|tls| router::tls_acceptor(&tls.certificate, &tls.key, tls.client_ca.as_deref()))
        .transpose()?;
    let metrics = Arc::new(HostMetrics::new());
    let logs = Arc::new(HttpRequestLog::new(config.logs_dir())?);
    let worker = Arc::new(Worker {
        router: Router::with_http_config(metrics.clone(), Some(logs), Some(http)),
        metrics,
        tls,
        address: std::net::SocketAddr::new(http.listen_address, http.port),
        listener: Mutex::new(Listening::Waiting),
        stop: Notify::new(),
        drained: Notify::new(),
    });
    crate::json_store::make_directory(&directory, 0o700)?;
    let listener = crate::unix_socket::bind_private(&path).await?;
    let _path = SocketPath(path);
    let keys = worker.router.clone();
    let refresh = tokio::spawn(async move { keys.refresh_jwks().await });
    let mut requests = JoinSet::new();
    let startup_deadline = tokio::time::Instant::now() + CONTROL_TIMEOUT;
    loop {
        let waiting = matches!(*worker.listener.lock().await, Listening::Waiting);
        tokio::select! {
            _ = worker.drained.notified() => break,
            _ = tokio::time::sleep_until(startup_deadline), if waiting => {
                if matches!(*worker.listener.lock().await, Listening::Waiting) {
                    break;
                }
            }
            Some(_) = requests.join_next(), if !requests.is_empty() => {},
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => {
                        tracing::warn!(%error, "the HTTP worker could not accept a control connection");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let worker = worker.clone();
                requests.spawn(async move {
                    let result = tokio::time::timeout(CONTROL_TIMEOUT, worker.answer(stream)).await;
                    match result {
                        Ok(Ok(Some((stream, pending)))) => {
                            if let Err(error) = finish_control(&worker, stream, pending).await {
                                tracing::warn!(%error, "HTTP worker long-lived control connection failed");
                            }
                        }
                        Ok(Ok(None)) => {},
                        Ok(Err(error)) => tracing::warn!(%error, "HTTP worker control request failed"),
                        Err(_) => tracing::warn!("HTTP worker control request timed out"),
                    }
                });
            }
        }
    }
    drop(listener);
    refresh.abort();
    while requests.join_next().await.is_some() {}
    Ok(())
}

#[cfg(test)]
mod tests;
