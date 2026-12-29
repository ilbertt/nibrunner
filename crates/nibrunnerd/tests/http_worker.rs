#![allow(clippy::unwrap_used, clippy::panic, clippy::expect_used)]

use std::net::Ipv4Addr;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use nibrunnerd::adapters::proxy::listener::HttpListener;
use nibrunnerd::adapters::proxy::worker::HttpWorkerClient;
use nibrunnerd::adapters::proxy::{RouteTable, Router};
use nibrunnerd::domain::metrics::HostMetrics;
use nibrunnerd::test_support::{app_hostname, app_id, http_worker};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

async fn legacy_worker(
    socket: tokio::net::UnixListener,
    listener: HttpListener,
    router: Arc<Router>,
    metrics: Arc<HostMetrics>,
) {
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let serving = HttpListener::from_listener(
        router.clone(),
        TcpListener::from_std(listener.duplicate_listener().unwrap()).unwrap(),
        None,
    )
    .unwrap();
    let mut listener = Some(listener);
    let stop = tokio::sync::Notify::new();
    let serving = serving.serve(stop.notified());
    tokio::pin!(serving);
    loop {
        let (stream, _) = tokio::select! {
            done = &mut serving => return done.unwrap(),
            accepted = socket.accept() => accepted.unwrap(),
        };
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap() == 0 {
            continue;
        }
        let request: Value = serde_json::from_str(&line).unwrap();
        let reply = match request.as_str() {
            Some("Active") => json!({"Active": metrics.proxy.open_requests()}),
            Some("Metrics") => json!({"Metrics": metrics.proxy.snapshot()}),
            Some("Export") => {
                stream.write_all(b"\"Ready\"\n").await.unwrap();
                assert_eq!(stream.read_u8().await.unwrap(), b'R');
                listener
                    .as_ref()
                    .unwrap()
                    .send_listener(&stream.into_inner().into_std().unwrap())
                    .unwrap();
                continue;
            }
            Some("Drain") => {
                listener.take();
                stop.notify_one();
                json!("Ready")
            }
            _ if request.get("Routes").is_some() => {
                let routes: Vec<_> = serde_json::from_value(request["Routes"].clone()).unwrap();
                router.apply(RouteTable::from_targets(&routes)).await;
                json!("Ready")
            }
            _ if request.get("Close").is_some() => json!("Ready"),
            _ => json!({"Failed": "invalid worker request"}),
        };
        stream.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
    }
}

#[tokio::test]
async fn a_legacy_stream_protects_only_its_own_app_after_listener_handoff() {
    use nibrunnerd::adapters::proxy::activator::AppActivator;
    use nibrunnerd::adapters::proxy::worker::process::DetachedHttpProxy;
    use nibrunnerd::domain::reconcile::idle::{apply_sleep, record_activity};
    use nibrunnerd::domain::report::routes::renderable_routes;
    use nibrunnerd::domain::waker::AppWaker;
    use nibrunnerd::test_support::*;
    use protocol::{AppId, DesiredInstanceState, HostPort, InstanceState, DEFAULT_IDLE_TIMEOUT_MS};

    tokio::time::timeout(Duration::from_secs(20), async {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let metrics = Arc::new(HostMetrics::new());
        let router = Router::new(metrics.clone(), None);
        let listener = HttpListener::bind(router.clone(), (Ipv4Addr::LOCALHOST, 0).into(), None)
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let config = http_worker::configuration(directory.path(), address);
        let mut host = test_host().await;
        let replacement = Arc::new(DetachedHttpProxy::new(
            &config,
            env!("CARGO_BIN_EXE_nibrunnerd").into(),
        ));
        Arc::get_mut(&mut host.host).unwrap().http_proxy = Some(replacement.clone());
        let streaming = AppId::parse("streaming").unwrap();
        let quiet = app_id();
        let guest = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let other_guest = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let unused = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = HostPort::new(unused.local_addr().unwrap().port()).unwrap();
        drop(unused);
        let activator = AppActivator::new(
            host.state.clone(),
            AppWaker::new(host.arc().clone()),
            host.metrics.clone(),
        );
        activator.serve(&[(quiet.clone(), port)]).await;
        host.volumes.provision(&desired_volume(|_| {})).await.unwrap();
        host.cache.lock().await.accept(desired_state(|state| {
            for id in [&streaming, &quiet] {
                state.instances.push(desired_instance(|i| {
                    i.app_id = id.clone();
                    i.desired_state = DesiredInstanceState::OnRequest;
                }));
            }
        }));
        for id in [&streaming, &quiet] {
            host.slot_for(id).await.unwrap();
            host.state
                .put_record(instance_record(|record| {
                    record.app_id = id.clone();
                    record.on_request = true;
                    if id == &streaming {
                        record.hostnames[0].hostname = protocol::Hostname::parse("stream.test").unwrap();
                        record.host_port = Some(HostPort::new(guest.local_addr().unwrap().port()).unwrap());
                    } else {
                        record.host_port = Some(port);
                        record.guest_ipv4 = Some(protocol::Ipv4Address::parse("127.0.0.1").unwrap());
                        record.http_port =
                            protocol::HttpPort::new(other_guest.local_addr().unwrap().port()).unwrap();
                    }
                }))
                .await;
        }
        let routes = renderable_routes(&host.state.records().await);
        router.apply(RouteTable::from_targets(&routes)).await;
        let directory = config.runtime_dir.join("http");
        std::fs::create_dir_all(&directory).unwrap();
        let socket = tokio::net::UnixListener::bind(directory.join("worker-legacy.sock")).unwrap();
        let old = tokio::spawn(legacy_worker(socket, listener, router.clone(), metrics.clone()));
        let mut request = TcpStream::connect(address).await.unwrap();
        request
            .write_all(b"GET / HTTP/1.1\r\nHost: stream.test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let (mut upstream, _) = guest.accept().await.unwrap();
        http_worker::read_headers(&mut upstream).await.unwrap();
        upstream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n")
            .await
            .unwrap();
        http_worker::read_headers(&mut request).await.unwrap();
        replacement.apply(routes.clone()).await.unwrap();
        let expired = || nibrunnerd::clock::now_ms() - DEFAULT_IDLE_TIMEOUT_MS as i64 - 1;
        for id in [&streaming, &quiet] {
            measured_quiet_since(&host.state, id, expired()).await;
        }
        metrics.proxy.began();
        apply_sleep(host.arc()).await;
        assert_eq!(
            host.state.record(&quiet).await.unwrap().state,
            InstanceState::Running
        );
        assert!(router.routes().await.is_empty());
        replacement.apply(routes).await.unwrap();
        assert!(router.routes().await.is_empty());
        metrics.proxy.ended();
        apply_sleep(host.arc()).await;
        assert_eq!(
            host.state.record(&quiet).await.unwrap().state,
            InstanceState::Idle
        );
        assert_eq!(
            host.state.record(&streaming).await.unwrap().state,
            InstanceState::Running
        );
        let mut next = TcpStream::connect(address).await.unwrap();
        next.write_all(
            format!(
                "GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                app_hostname().hostname
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let _probe = other_guest.accept().await.unwrap();
        let (mut restored, _) = other_guest.accept().await.unwrap();
        http_worker::read_headers(&mut restored).await.unwrap();
        restored
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        assert!(http_worker::read_headers(&mut next)
            .await
            .unwrap()
            .starts_with(b"HTTP/1.1 200"));
        assert_eq!(
            host.state.record(&quiet).await.unwrap().state,
            InstanceState::Starting
        );
        record_activity(&host).await;
        upstream.write_all(b"done").await.unwrap();
        let mut tail = Vec::new();
        request.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, b"done");
        old.await.unwrap();
        apply_sleep(host.arc()).await;
        assert_eq!(
            host.state.record(&streaming).await.unwrap().state,
            InstanceState::Running
        );
        measured_quiet_since(&host.state, &streaming, expired()).await;
        apply_sleep(host.arc()).await;
        assert_eq!(
            host.state.record(&streaming).await.unwrap().state,
            InstanceState::Idle
        );
        replacement.drain().await.unwrap();
        activator.serve(&[]).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_worker_process_finishes_a_response_after_its_control_client_is_dropped() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let directory = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let config = http_worker::configuration(directory.path(), address);
        let path = config.runtime_dir.join("http/process.sock");
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nibrunnerd"))
            .args(["http-worker", "--socket"])
            .arg(&path)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(config.to_toml().as_bytes()).await.unwrap();
        input.shutdown().await.unwrap();
        drop(input);
        let client = HttpWorkerClient::new(&path);
        while client.active().await.is_err() {
            assert!(child.try_wait().unwrap().is_none(), "the worker could not start");
            tokio::task::yield_now().await;
        }
        let guest = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        client
            .apply(http_worker::routes(guest.local_addr().unwrap().port()))
            .await
            .unwrap();
        client.attach(listener).await.unwrap();
        let (finish, finished) = oneshot::channel();
        let guest = tokio::spawn(async move {
            let (mut stream, _) = guest.accept().await.unwrap();
            http_worker::read_headers(&mut stream).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nbefore")
                .await
                .unwrap();
            finished.await.unwrap();
            stream.write_all(b"after").await.unwrap();
        });
        let mut request = TcpStream::connect(address).await.unwrap();
        request
            .write_all(
                format!(
                    "GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                    app_hostname().hostname
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert!(http_worker::read_headers(&mut request)
            .await
            .unwrap()
            .starts_with(b"HTTP/1.1 200"));
        let mut first = [0; 6];
        request.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"before");
        drop(client);

        let replacement = HttpWorkerClient::new(&path);
        assert_eq!(replacement.active().await.unwrap().get(&app_id()), Some(&1));
        replacement.drain().await.unwrap();
        assert!(child.try_wait().unwrap().is_none());
        finish.send(()).unwrap();
        let mut remaining = Vec::new();
        request.read_to_end(&mut remaining).await.unwrap();
        assert_eq!(remaining, b"after");
        assert!(child.wait().await.unwrap().success());
        guest.await.unwrap();
        assert!(!path.exists());
    })
    .await
    .expect("a standalone HTTP worker owns its listener and unfinished requests");
}

#[tokio::test]
#[ignore = "subprocess fixture; the daemon restart test invokes this"]
async fn a_daemon_process_owns_the_http_proxy_controller() {
    let path = std::path::PathBuf::from(std::env::var_os("NIBRUNNER_HTTP_FIXTURE").unwrap());
    let config = nibrunnerd::config::HostConfig::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let port = std::env::var("NIBRUNNER_HTTP_GUEST_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let proxy = nibrunnerd::adapters::proxy::worker::process::DetachedHttpProxy::new(
        &config,
        env!("CARGO_BIN_EXE_nibrunnerd").into(),
    );
    let mut host = nibrunnerd::test_support::test_host().await;
    std::sync::Arc::get_mut(&mut host.host).unwrap().http_proxy = Some(std::sync::Arc::new(proxy));
    host.state
        .put_record(nibrunnerd::test_support::instance_record(|record| {
            record.host_port = Some(protocol::HostPort::new(port).unwrap());
        }))
        .await;
    nibrunnerd::run::serve_proxy(host.arc()).await.unwrap();
    std::fs::write(path.with_extension("ready"), "ready").unwrap();
    std::future::pending::<()>().await;
}

#[tokio::test]
async fn killing_the_daemon_controller_keeps_the_listener_and_its_response_for_the_replacement() {
    use nibrunnerd::adapters::proxy::worker::process::DetachedHttpProxy;
    tokio::time::timeout(Duration::from_secs(20), async {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let config = http_worker::configuration(directory.path(), address);
        let path = directory.path().join("fixture.toml");
        std::fs::write(&path, config.to_toml()).unwrap();
        let guest = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut owner = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_daemon_process_owns_the_http_proxy_controller",
                "--ignored",
                "--nocapture",
            ])
            .env("NIBRUNNER_HTTP_FIXTURE", &path)
            .env(
                "NIBRUNNER_HTTP_GUEST_PORT",
                guest.local_addr().unwrap().port().to_string(),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        while !path.with_extension("ready").exists() {
            assert!(owner.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let replacement = DetachedHttpProxy::new(&config, env!("CARGO_BIN_EXE_nibrunnerd").into());
        let (forwarded, mut first_forward) = oneshot::channel();
        let (finish, finished) = oneshot::channel();
        let guest = tokio::spawn(async move {
            let (mut stream, _) = guest.accept().await.unwrap();
            let headers = http_worker::read_headers(&mut stream).await.unwrap();
            forwarded.send(headers).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nbefore")
                .await
                .unwrap();
            finished.await.unwrap();
            stream.write_all(b"after").await.unwrap();
        });
        let mut request = TcpStream::connect(address).await.unwrap();
        request
            .write_all(
                format!(
                    "GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                    app_hostname().hostname
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let headers = match http_worker::read_headers(&mut request).await {
            Ok(headers) => headers,
            Err(error) => panic!(
                "first response failed before handoff: {error}; controller={:?}; upstream saw headers={}; worker metrics={:?}",
                owner.try_wait().unwrap(), first_forward.try_recv().is_ok(), replacement.metrics().await
            ),
        };
        assert!(headers.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&headers));
        let mut first = [0; 6];
        request.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"before");
        owner.kill().await.unwrap();
        owner.wait().await.unwrap();
        drop(TcpStream::connect(address).await.unwrap());
        let new_guest = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        replacement
            .apply(http_worker::routes(new_guest.local_addr().unwrap().port()))
            .await
            .unwrap();
        assert_eq!(
            replacement
                .metrics()
                .await
                .unwrap()
                .iter()
                .map(|sample| sample.apps.get(&app_id()).map_or(0, |app| app.open))
                .sum::<u64>(),
            1
        );
        let new_guest = tokio::spawn(async move {
            let (mut stream, _) = new_guest.accept().await.unwrap();
            http_worker::read_headers(&mut stream).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nnew")
                .await
                .unwrap();
        });
        let mut next = TcpStream::connect(address).await.unwrap();
        next.write_all(
            format!(
                "GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                app_hostname().hostname
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        http_worker::read_headers(&mut next).await.unwrap();
        let mut body = Vec::new();
        next.read_to_end(&mut body).await.unwrap();
        assert_eq!(body, b"new");
        finish.send(()).unwrap();
        let mut tail = Vec::new();
        request.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, b"after");
        replacement.drain().await.unwrap();
        guest.await.unwrap();
        new_guest.await.unwrap();
    })
    .await
    .expect("the controller can be killed and replaced without losing a response or listener");
}
