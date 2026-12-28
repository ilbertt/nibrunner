use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use super::*;
use crate::test_support::{app_hostname, app_id, http_worker};

async fn worker(root: &Path, name: &str) -> (HttpWorkerClient, tokio::task::JoinHandle<io::Result<()>>) {
    let config = http_worker::configuration(root, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
    let path = config.runtime_dir.join(format!("http/{name}.sock"));
    let client = HttpWorkerClient::new(&path);
    let serving = tokio::spawn(serve(config, path));
    tokio::time::timeout(Duration::from_secs(3), async {
        while client.active().await.is_err() {
            assert!(
                !serving.is_finished(),
                "the worker exited before its socket was ready"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (client, serving)
}

async fn route(client: &HttpWorkerClient, port: u16) {
    client.apply(http_worker::routes(port)).await.unwrap();
}

async fn headers(stream: &mut TcpStream) -> String {
    String::from_utf8(http_worker::read_headers(stream).await.unwrap()).unwrap()
}

async fn request(address: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            format!(
                "GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                app_hostname().hostname
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    stream
}

#[tokio::test]
async fn a_replacement_accepts_requests_while_the_old_worker_finishes_its_response() {
    tokio::time::timeout(Duration::from_secs(10), async {
        crate::install_crypto_provider();
        let directory = tempfile::tempdir().unwrap();
        let config = http_worker::configuration(directory.path(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
        let proxy = process::DetachedHttpProxy::new(&config, "/unused".into());
        let (old, old_worker) = worker(directory.path(), "worker-old").await;
        let old_guest = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        route(&old, old_guest.local_addr().unwrap().port()).await;
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        old.attach(listener).await.unwrap();
        let (finish, finished) = oneshot::channel();
        let old_guest = tokio::spawn(async move {
            let (mut stream, _) = old_guest.accept().await.unwrap();
            headers(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nbefore")
                .await
                .unwrap();
            finished.await.unwrap();
            stream.write_all(b"after").await.unwrap();
        });
        let mut existing = request(address).await;
        assert!(headers(&mut existing).await.starts_with("HTTP/1.1 200"));
        let mut first = [0; 6];
        existing.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"before");
        assert_eq!(old.active().await.unwrap().get(&app_id()), Some(&1));
        let sample = old.metrics().await.unwrap();
        assert_eq!(sample.served.iter().sum::<u64>(), 1);
        assert_eq!(sample.apps[&app_id()].request_count, 1);
        assert_eq!(sample.apps[&app_id()].requests, [0, 1, 0, 0, 0]);
        assert_eq!(sample.apps[&app_id()].open, 1);
        assert_eq!(
            sample.answered.buckets.iter().sum::<u64>() + sample.answered.above_every_bucket,
            1
        );

        let shared = old.listener().await.unwrap();
        let (replacement, new_worker) = worker(directory.path(), "worker-replacement").await;
        let new_guest = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        route(&replacement, new_guest.local_addr().unwrap().port()).await;
        replacement.attach(shared).await.unwrap();
        old.drain().await.unwrap();
        let (finish_new, new_finished) = oneshot::channel();
        let new_guest = tokio::spawn(async move {
            let (mut stream, _) = new_guest.accept().await.unwrap();
            headers(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nn")
                .await
                .unwrap();
            new_finished.await.unwrap();
            stream.write_all(b"ew").await.unwrap();
        });
        let mut next = request(address).await;
        assert!(headers(&mut next).await.starts_with("HTTP/1.1 200"));
        let mut first = [0; 1];
        next.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"n");
        assert!(!old_worker.is_finished());

        let app = app_id();
        let idle = proxy.wait_until_idle(&app);
        tokio::pin!(idle);
        let still_busy = Duration::from_millis(25);
        assert!(tokio::time::timeout(still_busy, idle.as_mut()).await.is_err());
        finish_new.send(()).unwrap();
        let mut body = Vec::new();
        next.read_to_end(&mut body).await.unwrap();
        assert_eq!(body, b"ew");
        assert!(tokio::time::timeout(still_busy, idle.as_mut()).await.is_err());
        finish.send(()).unwrap();
        let mut tail = Vec::new();
        existing.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, b"after");
        idle.await.unwrap();
        old_worker.await.unwrap().unwrap();
        replacement.drain().await.unwrap();
        new_worker.await.unwrap().unwrap();
        old_guest.await.unwrap();
        new_guest.await.unwrap();
    })
    .await
    .expect("worker handoff preserves an old response while serving the replacement's routes");
}

#[tokio::test]
async fn an_unfinished_control_request_does_not_block_another_controller() {
    let directory = tempfile::tempdir().unwrap();
    let (client, serving) = worker(directory.path(), "control").await;
    let path = directory.path().join("runtime/http/control.sock");
    let mut stalled = UnixStream::connect(path).await.unwrap();
    stalled.write_all(b"{").await.unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(1), client.active())
        .await
        .unwrap()
        .unwrap()
        .is_empty());
    drop(stalled);
    client.drain().await.unwrap();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_suspension_refuses_open_streams_and_queued_requests_use_current_routes_after_release() {
    tokio::time::timeout(Duration::from_secs(10), async {
        crate::install_crypto_provider();
        let directory = tempfile::tempdir().unwrap();
        let (client, serving) = worker(directory.path(), "suspend").await;
        let app = app_id();
        let guest = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let initial_port = guest.local_addr().unwrap().port();
        route(&client, initial_port).await;
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        client.attach(listener).await.unwrap();

        let mut existing = request(address).await;
        let (mut original, _) = guest.accept().await.unwrap();
        headers(&mut original).await;
        original
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n")
            .await
            .unwrap();
        assert!(headers(&mut existing).await.starts_with("HTTP/1.1 200"));
        client.apply(Vec::new()).await.unwrap();
        assert!(client.prepare_suspension(&app).await.unwrap().is_none());
        route(&client, initial_port).await;

        let before_completion = crate::clock::now_ms();
        original.write_all(b"first").await.unwrap();
        let mut body = Vec::new();
        existing.read_to_end(&mut body).await.unwrap();
        assert_eq!(body, b"first");
        let lease = loop {
            if let Some(lease) = client.prepare_suspension(&app).await.unwrap() {
                break lease;
            }
        };
        assert!(lease.last_completed_request_ms().unwrap() >= before_completion);

        let other_app = protocol::AppId::parse("another-app").unwrap();
        let other_lease = client.prepare_suspension(&other_app).await.unwrap().unwrap();
        assert_eq!(other_lease.last_completed_request_ms(), None);
        drop(other_lease);
        assert!(client.prepare_suspension(&app).await.unwrap().is_none());

        let mut waiting = request(address).await;
        while client.metrics().await.unwrap().in_flight == 0 {}
        assert!(client.active().await.unwrap().is_empty());

        let replacement = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        route(&client, replacement.local_addr().unwrap().port()).await;
        client.close_connections_to(&app).await.unwrap();
        drop(original);
        drop(guest);
        drop(lease);

        let (mut replacement, _) = replacement.accept().await.unwrap();
        headers(&mut replacement).await;
        replacement
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nfresh")
            .await
            .unwrap();
        assert!(headers(&mut waiting).await.starts_with("HTTP/1.1 200"));
        body.clear();
        waiting.read_to_end(&mut body).await.unwrap();
        assert_eq!(body, b"fresh");

        client.drain().await.unwrap();
        serving.await.unwrap().unwrap();
    })
    .await
    .expect("suspension refused active streams and released queued requests onto fresh routes");
}

#[tokio::test]
async fn the_host_reserves_the_app_in_every_attached_worker_or_releases_them_all() {
    tokio::time::timeout(Duration::from_secs(10), async {
        crate::install_crypto_provider();
        let directory = tempfile::tempdir().unwrap();
        let config = http_worker::configuration(directory.path(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
        let proxy = process::DetachedHttpProxy::new(&config, "/unused".into());
        let (first, old) = worker(directory.path(), "worker-a").await;
        let (second, new) = worker(directory.path(), "worker-b").await;
        for worker in [&first, &second] {
            worker
                .attach(std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap())
                .await
                .unwrap();
        }
        let busy = second.prepare_suspension(&app_id()).await.unwrap().unwrap();
        assert!(proxy.prepare_suspension(&app_id()).await.unwrap().is_none());
        drop(busy);
        let held = loop {
            if let Some(held) = proxy.prepare_suspension(&app_id()).await.unwrap() {
                break held;
            }
            tokio::task::yield_now().await;
        };
        assert!(first.prepare_suspension(&app_id()).await.unwrap().is_none());
        assert!(second.prepare_suspension(&app_id()).await.unwrap().is_none());
        drop(held);
        first.drain().await.unwrap();
        second.drain().await.unwrap();
        old.await.unwrap().unwrap();
        new.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}
