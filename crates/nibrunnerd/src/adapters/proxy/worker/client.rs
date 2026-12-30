use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use protocol::AppId;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::wire::{self, Reply, Request, CONTROL_TIMEOUT};
use crate::domain::report::routes::RouteTarget;

#[must_use]
pub struct SuspensionLease {
    _stream: BufReader<UnixStream>,
    last_completed_request_ms: Option<i64>,
}

impl SuspensionLease {
    pub fn last_completed_request_ms(&self) -> Option<i64> {
        self.last_completed_request_ms
    }
}

#[derive(Clone)]
pub struct HttpWorkerClient {
    path: PathBuf,
}

impl HttpWorkerClient {
    pub fn new(path: &Path) -> Self {
        Self { path: path.into() }
    }

    async fn request(&self, message: Request) -> io::Result<(BufReader<UnixStream>, Reply)> {
        tokio::time::timeout(CONTROL_TIMEOUT, async {
            let mut stream = crate::unix_socket::connect(&self.path).await?;
            wire::write(&mut stream, &message).await?;
            let mut stream = BufReader::new(stream);
            let reply = wire::read(&mut stream).await?;
            Ok((stream, reply))
        })
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }

    fn ready(reply: Reply) -> io::Result<()> {
        match reply {
            Reply::Ready => Ok(()),
            Reply::Failed(message) => Err(io::Error::other(message)),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    async fn acknowledged(&self, message: Request) -> io::Result<()> {
        Self::ready(self.request(message).await?.1)
    }

    pub async fn apply(&self, routes: Vec<RouteTarget>) -> io::Result<()> {
        self.acknowledged(Request::Routes(routes)).await
    }

    pub async fn active(&self) -> io::Result<BTreeMap<AppId, u64>> {
        match self.request(Request::Active).await?.1 {
            Reply::Active(apps) => Ok(apps),
            Reply::Failed(message) => Err(io::Error::other(message)),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub async fn metrics(&self) -> io::Result<crate::domain::metrics::proxy::ProxySnapshot> {
        match self.request(Request::Metrics).await?.1 {
            Reply::Metrics(metrics) => Ok(metrics),
            Reply::Failed(message) => Err(io::Error::other(message)),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub async fn prepare_suspension(&self, app_id: &AppId) -> io::Result<Option<SuspensionLease>> {
        let (stream, reply) = self.request(Request::PrepareSuspension(app_id.clone())).await?;
        match reply {
            Reply::SuspensionPrepared {
                last_completed_request_ms,
            } => Ok(Some(SuspensionLease {
                _stream: stream,
                last_completed_request_ms,
            })),
            Reply::SuspensionBusy => Ok(None),
            Reply::Failed(message) if message == wire::INVALID_REQUEST => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the HTTP worker predates suspension leases",
            )),
            Reply::Failed(message) => Err(io::Error::other(message)),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    pub(super) async fn wait_until_idle(&self, app_id: &AppId) -> io::Result<()> {
        let (mut stream, reply) = self.request(Request::WaitUntilIdle(app_id.clone())).await?;
        if matches!(&reply, Reply::Failed(message) if message == wire::INVALID_REQUEST) {
            // A draining worker from before this operation can only report a point-in-time count.
            if self.active().await?.contains_key(app_id) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the HTTP worker cannot notify when active requests finish",
                ));
            }
            return Ok(());
        }
        Self::ready(reply)?;
        Self::ready(wire::read(&mut stream).await?)
    }

    pub async fn drain(&self) -> io::Result<()> {
        self.acknowledged(Request::Drain).await
    }

    pub async fn close_connections_to(&self, app_id: &AppId) -> io::Result<()> {
        self.acknowledged(Request::Close(app_id.clone())).await
    }

    pub async fn discard(&self, app_id: &AppId) -> io::Result<()> {
        self.acknowledged(Request::Discard(app_id.clone())).await
    }

    pub(super) async fn bind(&self) -> io::Result<()> {
        self.acknowledged(Request::Bind).await
    }

    pub async fn attach(&self, listener: std::net::TcpListener) -> io::Result<()> {
        let (stream, reply) = self.request(Request::Attach).await?;
        Self::ready(reply)?;
        let stream = wire::send_listener(stream.into_inner(), listener).await?;
        Self::ready(wire::read(&mut BufReader::new(stream)).await?)
    }

    pub async fn listener(&self) -> io::Result<std::net::TcpListener> {
        let (mut stream, reply) = self.request(Request::Export).await?;
        if matches!(&reply, Reply::Failed(message) if message == super::wire::NOT_LISTENING) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Self::ready(reply)?;
        // A normal read can consume the descriptor's payload and discard its ancillary data.
        stream.write_all(&[wire::DESCRIPTOR_READY]).await?;
        wire::receive_listener(stream.into_inner())
            .await
            .map(|(_, listener)| listener)
    }
}
