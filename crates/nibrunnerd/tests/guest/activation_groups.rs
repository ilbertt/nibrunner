use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use nibrunnerd::config::ActivationGroupsConfig;
use nibrunnerd::test_support::machine::{Answer, Tenant};
use protocol::{ActivationGroup, ActivationGroupEviction, ActivationGroupId, InstanceState, PendingReason};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::RunningHost;

const IDLE_TIMEOUT_MS: u64 = 60_000;
const GROUP_WAIT_MS: u64 = 20_000;
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);

async fn grouped_host(wait_timeout_ms: u64) -> Option<RunningHost> {
    crate::host_with(|config| {
        config.activation_groups = Some(ActivationGroupsConfig {
            wait_timeout_ms,
            max_waiting_per_group: NonZeroU32::new(2).unwrap(),
        });
    })
    .await
}

fn group(eviction: ActivationGroupEviction, max_active: u32) -> ActivationGroup {
    ActivationGroup {
        id: ActivationGroupId::parse("pool").unwrap(),
        max_active: NonZeroU32::new(max_active).unwrap(),
        eviction,
        constraints: Default::default(),
    }
}

fn member(group: &ActivationGroup, tenant: Tenant) -> Tenant {
    tenant.edited(|instance| {
        instance.activation_group = Some(group.id.clone());
        instance.config.resources.memory_mib = 128;
    })
}

async fn deploy(host: &RunningHost, group: &ActivationGroup, apps: &[Tenant]) {
    let mut document = host.document(apps);
    document.activation_groups.push(group.clone());
    host.write(&document).await;
}

async fn until_deferred(host: &RunningHost, app: &Tenant) {
    host.until(&format!("{} to be deferred by its group", app.app_id), |report| {
        report.instances.iter().any(|instance| {
            instance.app_id == app.app_id
                && instance.state == InstanceState::Pending
                && instance.pending_reason == Some(PendingReason::ActivationGroupFull)
                && instance.validated_at.is_none()
        })
    })
    .await;
}

async fn get(host: &RunningHost, app: &Tenant, path: &str) -> Answer {
    tokio::time::timeout(REQUEST_DEADLINE, async {
        loop {
            let response = host.get(app, path).await.unwrap();
            if response.status != 404 {
                return response;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the app's route reaches the proxy")
}

async fn open_request(host: &RunningHost, app: &Tenant, method: &str, body_headers: &str) -> TcpStream {
    let mut stream = TcpStream::connect(host.proxy_address()).await.unwrap();
    let request = format!(
        "{method} / HTTP/1.1\r\nhost: {}\r\nconnection: close\r\n{body_headers}",
        app.hostname
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

async fn read_response(mut stream: TcpStream) -> String {
    let mut response = String::new();
    tokio::time::timeout(REQUEST_DEADLINE, stream.read_to_string(&mut response))
        .await
        .expect("the proxy answers within its deadline")
        .unwrap();
    response
}

async fn assert_rotation(eviction: ActivationGroupEviction, victim_index: usize) {
    let Some(host) = grouped_host(GROUP_WAIT_MS).await else {
        return;
    };
    let group = group(eviction, 3);
    let pinned = member(&group, host.tenant(1).running());
    let first = member(&group, host.tenant(2).on_request(IDLE_TIMEOUT_MS));
    let second = member(&group, host.tenant(3).on_request(IDLE_TIMEOUT_MS));
    let incoming = member(&group, host.tenant(4).on_request(IDLE_TIMEOUT_MS));

    let mut apps = vec![pinned.clone()];
    deploy(&host, &group, &apps).await;
    host.until_state(&pinned.app_id, InstanceState::Running).await;
    let pinned_started_at = host.instance(&pinned.app_id).await.unwrap().started_at;

    for app in [&first, &second] {
        apps.push(app.clone());
        deploy(&host, &group, &apps).await;
        host.until_state(&app.app_id, InstanceState::Running).await;
        let written = get(&host, app, "/write?path=kept&body=durable").await;
        assert_eq!(written.status, 200, "{written:?}");
    }
    let recent = get(&host, &first, "/hang?ms=20").await;
    assert_eq!(recent.status, 200, "{recent:?}");

    apps.push(incoming.clone());
    deploy(&host, &group, &apps).await;
    until_deferred(&host, &incoming).await;

    let answer = get(&host, &incoming, "/").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    host.until_state(&incoming.app_id, InstanceState::Running).await;
    let admitted = host.instance(&incoming.app_id).await.unwrap();
    assert!(admitted.validated_at.is_some(), "{admitted:?}");
    assert_eq!(admitted.pending_reason, None, "{admitted:?}");

    let candidates = [&first, &second];
    let victim = candidates[victim_index];
    let survivor = candidates[1 - victim_index];
    host.until_state(&victim.app_id, InstanceState::Idle).await;
    assert_eq!(
        host.instance(&survivor.app_id).await.unwrap().state,
        InstanceState::Running
    );
    let resident = host.instance(&pinned.app_id).await.unwrap();
    assert_eq!(resident.state, InstanceState::Running);
    assert_eq!(resident.started_at, pinned_started_at);

    let restored = get(&host, victim, "/read?path=kept").await;
    assert_eq!(restored.status, 200, "{restored:?}");
    assert_eq!(restored.body, "durable");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lru_evicts_the_member_used_least_recently() {
    assert_rotation(ActivationGroupEviction::Lru {}, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fifo_evicts_the_oldest_on_request_member_after_recent_use() {
    assert_rotation(ActivationGroupEviction::Fifo {}, 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn none_keeps_its_resident_and_an_expired_wait_sends_retry_after() {
    const WAIT_MS: u64 = 1_000;
    let Some(host) = grouped_host(WAIT_MS).await else {
        return;
    };
    let group = group(ActivationGroupEviction::None {}, 1);
    let resident = member(&group, host.tenant(1).on_request(IDLE_TIMEOUT_MS));
    let incoming = member(&group, host.tenant(2).on_request(IDLE_TIMEOUT_MS));
    deploy(&host, &group, std::slice::from_ref(&resident)).await;
    host.until_state(&resident.app_id, InstanceState::Running).await;
    deploy(&host, &group, &[resident.clone(), incoming.clone()]).await;
    until_deferred(&host, &incoming).await;

    let (elapsed, response) = tokio::time::timeout(REQUEST_DEADLINE, async {
        loop {
            let started = Instant::now();
            let response = read_response(open_request(&host, &incoming, "GET", "\r\n").await).await;
            if !response.starts_with("HTTP/1.1 404 ") {
                return (started.elapsed(), response);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the deferred app's route reaches the proxy");
    assert!(response.starts_with("HTTP/1.1 503 "), "{response}");
    let (headers, _) = response.split_once("\r\n\r\n").unwrap();
    assert!(
        headers
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("retry-after: ")),
        "{response}"
    );
    assert!(
        elapsed >= Duration::from_millis(WAIT_MS),
        "refused after {elapsed:?}"
    );
    assert_eq!(
        host.instance(&resident.app_id).await.unwrap().state,
        InstanceState::Running
    );
    until_deferred(&host, &incoming).await;
    host.stop().await;
}

async fn until_open(host: &RunningHost, app: &Tenant) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while host.open_requests(app).await == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the proxy never opened a request for {}", app.app_id));
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_apps_activate_after_a_streamed_upload_finishes() {
    let Some(host) = grouped_host(GROUP_WAIT_MS).await else {
        return;
    };
    let group = group(ActivationGroupEviction::Lru {}, 1);
    let resident = member(&group, host.tenant(1).on_request(IDLE_TIMEOUT_MS));
    let first = member(&group, host.tenant(2).on_request(IDLE_TIMEOUT_MS));
    let second = member(&group, host.tenant(3).on_request(IDLE_TIMEOUT_MS));
    deploy(&host, &group, std::slice::from_ref(&resident)).await;
    host.until_state(&resident.app_id, InstanceState::Running).await;
    assert_eq!(get(&host, &resident, "/").await.status, 200);
    deploy(&host, &group, &[resident.clone(), first.clone(), second.clone()]).await;
    until_deferred(&host, &first).await;
    until_deferred(&host, &second).await;

    let mut upload = open_request(&host, &resident, "POST", "content-length: 2\r\n\r\na").await;
    until_open(&host, &resident).await;
    {
        let waiters = async { tokio::join!(get(&host, &first, "/"), get(&host, &second, "/")) };
        tokio::pin!(waiters);
        let queued = async {
            tokio::join!(until_open(&host, &first), until_open(&host, &second));
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        tokio::select! {
            answers = &mut waiters => panic!("the waiters answered while the upload was incomplete: {answers:?}"),
            () = queued => {}
        }
        let report = host.report().await;
        for app in [&first, &second] {
            let pending = report
                .instances
                .iter()
                .find(|instance| instance.app_id == app.app_id)
                .unwrap();
            assert_eq!(
                pending.pending_reason,
                Some(PendingReason::ActivationGroupFull),
                "{pending:?}"
            );
        }
        assert_eq!(
            host.instance(&resident.app_id).await.unwrap().state,
            InstanceState::Running
        );
        upload.write_all(b"b").await.unwrap();
        let (uploaded, (first_answer, second_answer)) = tokio::join!(read_response(upload), waiters.as_mut());
        assert!(uploaded.starts_with("HTTP/1.1 200 "), "{uploaded}");
        assert_eq!(first_answer.status, 200, "{first_answer:?}");
        assert_eq!(second_answer.status, 200, "{second_answer:?}");
        host.until_state(&resident.app_id, InstanceState::Idle).await;
    }
    host.stop().await;
}
