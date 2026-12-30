use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures::future::try_join_all;
use protocol::AppId;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, OnceCell, RwLock, RwLockReadGuard};

use super::client::SuspensionLease;
use super::HttpWorkerClient;
use crate::adapters::worker_process::install_program;
use crate::config::HostConfig;
use crate::domain::metrics::proxy::ProxySnapshot;
use crate::domain::report::routes::RouteTarget;

pub(crate) struct WorkerSuspension<'a> {
    leases: Vec<SuspensionLease>,
    _handoff: RwLockReadGuard<'a, ()>,
}

impl WorkerSuspension<'_> {
    pub(crate) fn last_completed_request_ms(&self) -> Option<i64> {
        self.leases
            .iter()
            .filter_map(SuspensionLease::last_completed_request_ms)
            .max()
    }
}

pub struct DetachedHttpProxy {
    handoff: RwLock<()>,
    config: HostConfig,
    executable: PathBuf,
    program: OnceCell<PathBuf>,
    current: Mutex<Option<PathBuf>>,
    draining: Mutex<BTreeMap<PathBuf, DrainingRoutes>>,
    samples: Mutex<BTreeMap<PathBuf, ProxySnapshot>>,
}

#[derive(PartialEq, Eq)]
enum DrainingRoutes {
    Published,
    Withdrawn,
}

enum Reservation {
    Leased(SuspensionLease),
    Withdrawn,
    Busy,
}

fn legacy_reservation(sample: &ProxySnapshot, app: &AppId) -> io::Result<Reservation> {
    if sample.apps.get(app).is_some_and(|activity| activity.open != 0) {
        return Ok(Reservation::Busy);
    }
    // Legacy workers count a request in flight before route lookup, but only open
    // its app guard after authorization. A copied route can still be used in that gap.
    // At most request_count open requests have received headers. The rest must
    // still be in flight, and already have an app guard.
    let minimum_awaiting_headers: u64 = sample
        .apps
        .values()
        .map(|activity| activity.open.saturating_sub(activity.request_count))
        .sum();
    if sample.in_flight != minimum_awaiting_headers {
        return Err(io::Error::other(
            "the legacy worker still has requests that may use its old routes",
        ));
    }
    Ok(Reservation::Withdrawn)
}

fn sleep_blocked(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("HTTP worker {} blocks idle sleep: {error}", path.display()),
    )
}

async fn worker_exited(path: &Path) -> bool {
    matches!(crate::unix_socket::connect(path).await, Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
}

async fn allow_worker_exit(path: &Path, outcome: io::Result<()>) -> io::Result<()> {
    match outcome {
        Err(error) if !worker_exited(path).await => Err(error),
        _ => Ok(()),
    }
}

impl DetachedHttpProxy {
    pub fn new(config: &HostConfig, executable: PathBuf) -> Self {
        Self {
            handoff: RwLock::new(()),
            config: config.clone(),
            executable,
            program: OnceCell::new(),
            current: Mutex::new(None),
            draining: Mutex::default(),
            samples: Mutex::new(BTreeMap::new()),
        }
    }

    async fn program(&self) -> io::Result<&PathBuf> {
        self.program
            .get_or_try_init(|| async {
                let source = self.executable.clone();
                let directory = self.config.state_dir.join("http-worker");
                tokio::task::spawn_blocking(move || install_program(&directory, &std::fs::read(source)?))
                    .await
                    .map_err(io::Error::other)?
            })
            .await
    }

    async fn launch(&self, path: &Path) -> io::Result<HttpWorkerClient> {
        let mut command = tokio::process::Command::new(self.program().await?);
        command
            .arg("http-worker")
            .arg("--socket")
            .arg(path)
            .current_dir("/")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(false);
        command.as_std_mut().process_group(0);
        let mut child = command.spawn()?;
        let starting = async {
            let mut input = child
                .stdin
                .take()
                .expect("the worker receives configuration on a pipe");
            input.write_all(self.config.to_toml().as_bytes()).await?;
            input.shutdown().await?;
            drop(input);
            let client = HttpWorkerClient::new(path);
            loop {
                if client.active().await.is_ok() {
                    return Ok(client);
                }
                if child.try_wait()?.is_some() {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        match tokio::time::timeout(super::wire::CONTROL_TIMEOUT, starting).await {
            Ok(Ok(client)) => {
                tokio::spawn(async move {
                    let _ = child.wait().await;
                });
                Ok(client)
            }
            outcome => {
                let _ = child.kill().await;
                Err(match outcome {
                    Ok(Err(error)) => error,
                    _ => io::ErrorKind::TimedOut.into(),
                })
            }
        }
    }

    async fn workers(&self) -> io::Result<Vec<(PathBuf, HttpWorkerClient)>> {
        let entries = match std::fs::read_dir(self.config.runtime_dir.join("http")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(error) => return Err(error),
        };
        let mut workers = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_name().as_encoded_bytes().starts_with(b"worker-")
                || !entry.file_type()?.is_socket()
            {
                continue;
            }
            let path = entry.path();
            let client = HttpWorkerClient::new(&path);
            match client.active().await {
                Ok(_) => workers.push((path.clone(), client)),
                Err(_) if worker_exited(&path).await => {
                    let _ = std::fs::remove_file(path);
                }
                Err(error) => return Err(sleep_blocked(&path, error)),
            }
        }
        Ok(workers)
    }

    async fn listener(&self, workers: &[(PathBuf, HttpWorkerClient)]) -> io::Result<Option<TcpListener>> {
        let http = self
            .config
            .proxy
            .http
            .as_ref()
            .ok_or(io::ErrorKind::InvalidInput)?;
        let address = SocketAddr::new(http.listen_address, http.port);
        for (path, worker) in workers {
            match worker.listener().await {
                Ok(listener) if listener.local_addr()? == address => return Ok(Some(listener)),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotConnected => {}
                Err(_) if worker_exited(path).await => {}
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "could not retrieve the HTTP listener from {}: {error}",
                            path.display()
                        ),
                    ))
                }
            }
        }
        Ok(None)
    }

    pub async fn apply(&self, routes: Vec<RouteTarget>) -> io::Result<()> {
        let mut current = self.current.lock().await;
        if let Some(path) = current.as_ref() {
            if HttpWorkerClient::new(path).active().await.is_err() {
                *current = None;
            }
        }
        let workers = self.workers().await?;
        if !workers.is_empty() {
            self.metrics().await?;
        }
        if current.is_none() {
            // A new listener must not start forwarding behind an existing suspension lease.
            let _handoff = self.handoff.write().await;
            let listener = self.listener(&workers).await?;
            let path = self
                .config
                .runtime_dir
                .join("http")
                .join(format!("worker-{}.sock", uuid::Uuid::new_v4().simple()));
            let worker = self.launch(&path).await?;
            let ready = async {
                worker.apply(routes.clone()).await?;
                match listener {
                    Some(listener) => worker.attach(listener).await,
                    None => worker.bind().await,
                }
            }
            .await;
            if let Err(error) = ready {
                let _ = worker.drain().await;
                return Err(error);
            }
            *current = Some(path);
        }
        let path = current
            .as_ref()
            .expect("a successful launch installs the current worker");
        HttpWorkerClient::new(path).apply(routes.clone()).await?;
        // A draining worker may predate Basic auth or public-only DNS enforcement. Sending
        // an unknown policy would leave its entire previous route table in effect.
        let mut draining_routes = routes;
        draining_routes.retain(|route| match &route.access {
            protocol::AccessPolicy::Public => true,
            protocol::AccessPolicy::Basic(_) => false,
            protocol::AccessPolicy::Jwt(jwt) => matches!(jwt.public_keys, protocol::JwtPublicKeys::Pem(_)),
        });
        let mut draining = self.draining.lock().await;
        draining.retain(|previous, _| workers.iter().any(|(live, _)| live == previous));
        for (previous, worker) in workers {
            if &previous == path || draining.get(&previous) == Some(&DrainingRoutes::Withdrawn) {
                continue;
            }
            draining.remove(&previous);
            let result = async {
                worker.apply(draining_routes.clone()).await?;
                worker.drain().await
            }
            .await;
            match result {
                Ok(()) => {
                    draining.insert(previous, DrainingRoutes::Published);
                }
                Err(_) if worker_exited(&previous).await => {}
                Err(error) => return Err(sleep_blocked(&previous, error)),
            }
        }
        Ok(())
    }

    async fn reserve_worker(
        &self,
        path: &Path,
        worker: &HttpWorkerClient,
        app: &AppId,
    ) -> io::Result<Reservation> {
        if self.draining.lock().await.get(path) != Some(&DrainingRoutes::Withdrawn) {
            match worker.prepare_suspension(app).await {
                Ok(Some(lease)) => return Ok(Reservation::Leased(lease)),
                Ok(None) => return Ok(Reservation::Busy),
                Err(error) if error.kind() == io::ErrorKind::Unsupported => {}
                Err(error) => return Err(error),
            }
            let mut draining = self.draining.lock().await;
            let Some(routes) = draining.get_mut(path) else {
                return Err(io::Error::other(
                    "the legacy worker has not acknowledged listener handoff",
                ));
            };
            if *routes == DrainingRoutes::Published {
                // Drain stops accepts, but existing connections can still submit requests.
                // Route refreshes must never reopen forwarding on this worker.
                worker.apply(Vec::new()).await.map_err(|error| {
                    io::Error::other(format!("could not withdraw the legacy worker's routes: {error}"))
                })?;
                *routes = DrainingRoutes::Withdrawn;
            }
        }
        legacy_reservation(&worker.metrics().await?, app)
    }

    pub(crate) async fn prepare_suspension(&self, app: &AppId) -> io::Result<Option<WorkerSuspension<'_>>> {
        let handoff = self.handoff.read().await;
        let mut leases = Vec::new();
        for (path, worker) in self.workers().await? {
            match self.reserve_worker(&path, &worker, app).await {
                Ok(Reservation::Leased(lease)) => leases.push(lease),
                Ok(Reservation::Busy) => return Ok(None),
                Ok(Reservation::Withdrawn) => {}
                Err(error) => return Err(sleep_blocked(&path, error)),
            }
        }
        if leases.is_empty() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(Some(WorkerSuspension {
            leases,
            _handoff: handoff,
        }))
    }

    pub async fn wait_until_idle(&self, app_id: &AppId) -> io::Result<()> {
        let workers = self.workers().await?;
        try_join_all(workers.into_iter().map(|(path, worker)| async move {
            allow_worker_exit(&path, worker.wait_until_idle(app_id).await).await
        }))
        .await?;
        Ok(())
    }

    pub async fn metrics(&self) -> io::Result<Vec<ProxySnapshot>> {
        let workers = self.workers().await?;
        if workers.is_empty() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let mut samples = self.samples.lock().await;
        let mut live = BTreeSet::new();
        for (path, worker) in workers {
            match worker.metrics().await {
                Ok(sample) => {
                    live.insert(path.clone());
                    samples.insert(path, sample);
                }
                Err(_) if worker_exited(&path).await => {}
                Err(error) => return Err(sleep_blocked(&path, error)),
            }
        }
        for (path, sample) in samples.iter_mut() {
            if !live.contains(path) {
                sample.in_flight = 0;
                for app in sample.apps.values_mut() {
                    app.open = 0;
                }
            }
        }
        Ok(samples.values().cloned().collect())
    }

    pub async fn close_connections_to(&self, app_id: &AppId) -> io::Result<()> {
        for (path, worker) in self.workers().await? {
            allow_worker_exit(&path, worker.close_connections_to(app_id).await).await?;
        }
        Ok(())
    }

    pub async fn discard(&self, app_id: &AppId) -> io::Result<()> {
        for (path, worker) in self.workers().await? {
            allow_worker_exit(&path, worker.discard(app_id).await).await?;
        }
        Ok(())
    }

    pub async fn drain(&self) -> io::Result<()> {
        for (path, worker) in self.workers().await? {
            allow_worker_exit(&path, worker.drain().await).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::metrics::proxy::ProxyMetrics;
    use crate::test_support::app_id;

    #[test]
    fn a_legacy_request_waiting_for_headers_protects_its_app_but_an_unattributed_request_blocks_all() {
        let metrics = ProxyMetrics::default();
        let quiet = app_id();
        let busy = AppId::parse("busy").unwrap();
        metrics.began();
        let _request = metrics.open(&busy);
        assert!(matches!(
            legacy_reservation(&metrics.snapshot(), &busy),
            Ok(Reservation::Busy)
        ));
        assert!(matches!(
            legacy_reservation(&metrics.snapshot(), &quiet),
            Ok(Reservation::Withdrawn)
        ));
        metrics.began();
        assert!(legacy_reservation(&metrics.snapshot(), &quiet).is_err());
        metrics.answered(
            crate::domain::metrics::Outcome::Served,
            Duration::ZERO,
            Some(&busy),
        );
        metrics.ended();
        assert!(legacy_reservation(&metrics.snapshot(), &quiet).is_err());
    }

    #[tokio::test]
    async fn an_unsupported_reservation_without_a_confirmed_handoff_names_the_worker_and_blocks_sleep() {
        use super::super::wire::{self, Reply, Request};
        use tokio::io::BufReader;
        let directory = tempfile::tempdir().unwrap();
        let config =
            crate::test_support::http_worker::configuration(directory.path(), "127.0.0.1:0".parse().unwrap());
        let proxy = DetachedHttpProxy::new(&config, "/unused".into());
        let path = config.runtime_dir.join("http/worker-unconfirmed.sock");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = crate::unix_socket::bind_private(&path).await.unwrap();
        let answering = async {
            for reply in [
                Reply::Active(BTreeMap::new()),
                Reply::Failed(wire::INVALID_REQUEST.into()),
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let _ = wire::read::<Request>(&mut stream).await.unwrap();
                wire::write(stream.get_mut(), &reply).await.unwrap();
            }
        };
        let app = app_id();
        let (result, ()) = tokio::join!(proxy.prepare_suspension(&app), answering);
        let error = result.err().unwrap().to_string();
        assert!(error.contains("worker-unconfirmed.sock"));
        assert!(error.contains("blocks idle sleep"));
        assert!(error.contains("handoff"));
    }

    #[tokio::test]
    async fn a_failed_control_request_is_ignored_only_after_its_worker_exits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("worker.sock");
        let listener = crate::unix_socket::bind_private(&path).await.unwrap();
        assert!(allow_worker_exit(&path, Err(io::ErrorKind::BrokenPipe.into()))
            .await
            .is_err());
        drop(listener);
        assert!(allow_worker_exit(&path, Err(io::ErrorKind::BrokenPipe.into()))
            .await
            .is_ok());
    }
}
