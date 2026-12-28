use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
#[cfg(test)]
use std::time::Duration;

use protocol::{ActivationGroupId, AppId, DeploymentId, DesiredInstance, DesiredInstanceState};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::ActivationGroupsConfig;
use crate::ports::{WakeFailure, WakeRefusal};

#[derive(PartialEq, Eq, Clone)]
struct Request {
    app: AppId,
    deployment: DeploymentId,
}

impl Request {
    fn matches(&self, wanted: &DesiredInstance) -> bool {
        self.app == wanted.app_id && self.deployment == wanted.deployment_id
    }
}

struct Entry {
    admitted: bool,
    wait: Option<crate::domain::metrics::activation::WaitGuard>,
    request: Request,
    callers: usize,
}

struct Line {
    entries: VecDeque<Entry>,
    members: BTreeSet<AppId>,
    changed: watch::Sender<()>,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            members: BTreeSet::new(),
            changed: watch::Sender::new(()),
        }
    }
}

type Lines = BTreeMap<ActivationGroupId, Line>;

#[derive(Default)]
pub(crate) struct Waiters {
    metrics: std::sync::OnceLock<std::sync::Weak<crate::domain::metrics::HostMetrics>>,
    lines: Mutex<Lines>,
}

impl Waiters {
    pub(crate) fn track(&self, metrics: &Arc<crate::domain::metrics::HostMetrics>) {
        self.metrics.get_or_init(|| Arc::downgrade(metrics));
    }

    pub(crate) fn admitted(&self, wanted: &DesiredInstance) {
        let Some(id) = &wanted.activation_group else {
            return;
        };
        let mut lines = self.lines();
        if let Some(head) = lines
            .get_mut(id)
            .and_then(|line| line.entries.front_mut())
            .filter(|head| head.request.matches(wanted))
        {
            head.admitted = true;
            head.wait.take();
        }
    }

    fn lines(&self) -> MutexGuard<'_, Lines> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn snapshot(&self, instances: &[DesiredInstance]) -> BTreeMap<ActivationGroupId, Vec<AppId>> {
        let current: BTreeMap<_, _> = instances
            .iter()
            .filter(|wanted| wanted.desired_state == DesiredInstanceState::OnRequest)
            .map(|wanted| (&wanted.app_id, wanted))
            .collect();
        self.lines()
            .iter()
            .filter_map(|(group, line)| {
                let apps: Vec<_> = line
                    .entries
                    .iter()
                    .filter(|entry| !entry.admitted)
                    .filter(|entry| {
                        current.get(&entry.request.app).is_some_and(|wanted| {
                            wanted.activation_group.as_ref() == Some(group) && entry.request.matches(wanted)
                        })
                    })
                    .map(|entry| entry.request.app.clone())
                    .collect();
                (!apps.is_empty()).then(|| (group.clone(), apps))
            })
            .collect()
    }

    pub(crate) fn notify(&self, app: &AppId) {
        for line in self.lines().values() {
            if line.members.contains(app) {
                line.changed.send_replace(());
            }
        }
    }

    pub(crate) fn follow_members(&self, wanted: &DesiredInstance, peers: &[AppId]) {
        let Some(id) = &wanted.activation_group else {
            return;
        };
        let mut lines = self.lines();
        if let Some(line) = lines.get_mut(id) {
            line.members = peers
                .iter()
                .chain(std::iter::once(&wanted.app_id))
                .cloned()
                .collect();
        }
    }

    pub(crate) fn may_start(&self, wanted: &DesiredInstance) -> bool {
        let Some(id) = &wanted.activation_group else {
            return true;
        };
        wanted.desired_state == DesiredInstanceState::Running
            || self
                .lines()
                .get(id)
                .and_then(|line| line.entries.front())
                .is_none_or(|head| head.request.matches(wanted))
    }

    pub(crate) fn join(
        self: &Arc<Self>,
        group: &ActivationGroupId,
        wanted: &DesiredInstance,
        settings: ActivationGroupsConfig,
        deadline: Instant,
    ) -> Result<Ticket, WakeRefusal> {
        if Instant::now() >= deadline {
            return Err(expired());
        }
        let mut lines = self.lines();
        let line = lines.entry(group.clone()).or_default();
        let request = Request {
            app: wanted.app_id.clone(),
            deployment: wanted.deployment_id.clone(),
        };
        if let Some(entry) = line.entries.iter_mut().find(|entry| entry.request == request) {
            entry.callers += 1;
        } else {
            if line.entries.len() >= settings.max_waiting_per_group.get() as usize {
                return Err(WakeRefusal::Failed {
                    kind: WakeFailure::GroupQueueFull,
                    reason: "the activation group queue is full".into(),
                });
            }
            let wait = self
                .metrics
                .get()
                .and_then(std::sync::Weak::upgrade)
                .map(|metrics| metrics.activation.waiting());
            line.entries.push_back(Entry {
                admitted: false,
                wait,
                request: request.clone(),
                callers: 1,
            });
        }
        Ok(Ticket {
            group: group.clone(),
            request,
            waiters: self.clone(),
            changes: line.changed.subscribe(),
            deadline,
        })
    }
}

pub(crate) fn expired() -> WakeRefusal {
    WakeRefusal::Failed {
        kind: WakeFailure::GroupTimeout,
        reason: "the activation group did not free a place in time".into(),
    }
}

pub(crate) struct Ticket {
    group: ActivationGroupId,
    request: Request,
    waiters: Arc<Waiters>,
    changes: watch::Receiver<()>,
    deadline: Instant,
}

impl Ticket {
    pub(crate) fn current(&self, wanted: &DesiredInstance) -> bool {
        self.request.matches(wanted) && Some(&self.group) == wanted.activation_group.as_ref()
    }

    pub(crate) async fn changed(&mut self, desired: &mut watch::Receiver<u64>) -> Result<(), WakeRefusal> {
        loop {
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(self.deadline) => return Err(expired()),
                _ = desired.changed() => return Ok(()),
                _ = self.changes.changed() => {
                    let lines = self.waiters.lines();
                    if lines.get(&self.group).and_then(|line| line.entries.front()).is_some_and(|head| head.request == self.request) {
                        return Ok(());
                    }
                }
            }
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut lines = self.waiters.lines();
        let Some(line) = lines.get_mut(&self.group) else {
            return;
        };
        let Some(index) = line
            .entries
            .iter()
            .position(|entry| entry.request == self.request)
        else {
            return;
        };
        line.entries[index].callers -= 1;
        if line.entries[index].callers != 0 {
            return;
        }
        line.entries.remove(index);
        if line.entries.is_empty() {
            lines.remove(&self.group);
        } else if index == 0 {
            line.changed.send_replace(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::desired_instance;

    fn member(name: &str) -> DesiredInstance {
        desired_instance(|d| {
            d.app_id = AppId::parse(name).unwrap();
            d.desired_state = DesiredInstanceState::OnRequest;
            d.activation_group = Some(ActivationGroupId::parse("one").unwrap());
        })
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_demand_shares_one_place_and_cancellation_advances_fifo() {
        let waiters = Arc::new(Waiters::default());
        let a = member("a");
        let b = member("b");
        let c = member("c");
        let group = a.activation_group.as_ref().unwrap();
        let settings = ActivationGroupsConfig {
            wait_timeout_ms: 500,
            max_waiting_per_group: 2.try_into().unwrap(),
        };
        let join = |app| waiters.join(group, app, settings, Instant::now() + Duration::from_millis(500));
        let first = join(&a).unwrap();
        let second = join(&a).unwrap();
        let mut next = join(&b).unwrap();
        assert!(matches!(
            join(&c),
            Err(WakeRefusal::Failed {
                kind: WakeFailure::GroupQueueFull,
                ..
            })
        ));
        let (_tx, mut desired) = watch::channel(0);
        let mut ready = Box::pin(next.changed(&mut desired));
        drop(first);
        waiters.follow_members(&a, &[]);
        waiters.notify(&a.app_id);
        assert!(futures::poll!(&mut ready).is_pending());
        assert!(!waiters.may_start(&b));
        drop(second);
        ready.await.unwrap();
        assert!(waiters.may_start(&b));
        assert!(!waiters.may_start(&c));
        drop(next);
        assert!(waiters.lines().is_empty());
    }

    #[test]
    fn a_snapshot_keeps_current_deployments_in_fifo_order_and_omits_obsolete_tickets() {
        let waiters = Arc::new(Waiters::default());
        let replaced = member("replaced");
        let mut moved = member("moved");
        let mut stopped = member("stopped");
        let first = member("z-first");
        let mut replacement = replaced.clone();
        replacement.deployment_id = DeploymentId::parse("replacement").unwrap();
        let group = first.activation_group.clone().unwrap();
        let settings = ActivationGroupsConfig {
            wait_timeout_ms: 500,
            max_waiting_per_group: 8.try_into().unwrap(),
        };
        let mut tickets = [
            replaced,
            moved.clone(),
            stopped.clone(),
            member("removed"),
            first.clone(),
            first.clone(),
            replacement.clone(),
        ]
        .iter()
        .map(|app| {
            waiters
                .join(&group, app, settings, Instant::now() + Duration::from_secs(1))
                .unwrap()
        })
        .collect::<Vec<_>>();
        moved.activation_group = Some(ActivationGroupId::parse("two").unwrap());
        stopped.desired_state = DesiredInstanceState::Stopped;
        let current = [replacement.clone(), moved, stopped, first.clone()];
        assert_eq!(
            waiters.snapshot(&current)[&group],
            [first.app_id, replacement.app_id]
        );
        tickets.clear();
        assert!(waiters.snapshot(&current).is_empty());
    }

    #[tokio::test]
    async fn a_granted_request_leaves_the_report_and_metrics_before_readiness() {
        let waiters = Arc::new(Waiters::default());
        let metrics = Arc::new(crate::domain::metrics::HostMetrics::new());
        waiters.track(&metrics);
        let app = member("waiting");
        let group = app.activation_group.as_ref().unwrap();
        let settings = ActivationGroupsConfig {
            wait_timeout_ms: 1000,
            max_waiting_per_group: 1.try_into().unwrap(),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let _first = waiters.join(group, &app, settings, deadline).unwrap();
        let _joined = waiters.join(group, &app, settings, deadline).unwrap();
        assert_eq!(metrics.activation.depth(), 1);
        assert_eq!(waiters.snapshot(std::slice::from_ref(&app))[group].len(), 1);
        waiters.admitted(&app);
        assert!(waiters.snapshot(std::slice::from_ref(&app)).is_empty());
        assert_eq!(metrics.activation.depth(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_activity_cannot_extend_a_queue_deadline() {
        let waiters = Arc::new(Waiters::default());
        let a = member("a");
        let group = a.activation_group.as_ref().unwrap();
        let settings = ActivationGroupsConfig {
            wait_timeout_ms: 10,
            max_waiting_per_group: 1.try_into().unwrap(),
        };
        let deadline = Instant::now() + Duration::from_millis(10);
        let mut ticket = waiters.join(group, &a, settings, deadline).unwrap();
        let (_tx, mut desired) = watch::channel(0);
        waiters.follow_members(&a, &[]);
        waiters.notify(&a.app_id);
        ticket.changed(&mut desired).await.unwrap();
        assert_eq!(ticket.changed(&mut desired).await, Err(expired()));
        assert!((deadline..=deadline + Duration::from_millis(1)).contains(&Instant::now()));
        assert_eq!(
            waiters.join(group, &a, settings, Instant::now()).err(),
            Some(expired())
        );
    }
    #[tokio::test(start_paused = true)]
    async fn capacity_changes_only_notify_the_group_that_owns_the_member() {
        let waiters = Arc::new(Waiters::default());
        let a = member("waiting");
        let mut b = member("other");
        b.activation_group = Some(ActivationGroupId::parse("two").unwrap());
        let settings = ActivationGroupsConfig {
            wait_timeout_ms: 100,
            max_waiting_per_group: 1.try_into().unwrap(),
        };
        let join = |app: &DesiredInstance| {
            waiters
                .join(
                    app.activation_group.as_ref().unwrap(),
                    app,
                    settings,
                    Instant::now() + Duration::from_millis(100),
                )
                .unwrap()
        };
        let mut first = join(&a);
        let second = join(&b);
        let peer = AppId::parse("peer").unwrap();
        waiters.follow_members(&a, std::slice::from_ref(&peer));
        waiters.follow_members(&b, &[]);
        waiters.notify(&peer);
        assert!(first.changes.has_changed().unwrap());
        assert!(!second.changes.has_changed().unwrap());
        first.changes.borrow_and_update();
        waiters.follow_members(&a, &[]);
        waiters.follow_members(&b, std::slice::from_ref(&peer));
        waiters.notify(&peer);
        assert!(!first.changes.has_changed().unwrap());
        assert!(second.changes.has_changed().unwrap());
    }

    async fn saturated_host(limit_ms: u64) -> (crate::test_support::TestHost, tokio::net::TcpListener) {
        use crate::test_support::*;
        let mut host = test_host().await;
        Arc::get_mut(&mut host.host).unwrap().config.activation_groups = Some(ActivationGroupsConfig {
            wait_timeout_ms: limit_ms,
            max_waiting_per_group: 1.try_into().unwrap(),
        });
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        host.volumes.provision(&desired_volume(|_| {})).await.unwrap();
        host.state.modify(|s| s.isolated = true).await;
        host.state
            .put_record(instance_record(|r| {
                r.state = protocol::InstanceState::Idle;
                r.on_request = true;
                r.guest_ipv4 = Some(crate::domain::health::probe::loopback());
                r.http_port = protocol::HttpPort::new(listener.local_addr().unwrap().port()).unwrap();
            }))
            .await;
        let mut pinned = member("pinned");
        pinned.desired_state = DesiredInstanceState::Running;
        host.cache.lock().await.accept(desired_state(|d| {
            d.activation_groups.push(
                serde_json::from_value(serde_json::json!({
                    "id":"one","maxActive":1,"eviction":{"kind":"none"}
                }))
                .unwrap(),
            );
            d.instances = vec![member("app-1"), pinned];
        }));
        (host, listener)
    }

    async fn rotating_host(
        wait_ms: u64,
        budget: u64,
        refuse_sleep: bool,
    ) -> (crate::test_support::TestHost, tokio::net::TcpListener) {
        use crate::adapters::vm::VmStatus;
        use crate::ports::{MockVmm, VmError};
        use crate::test_support::*;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (mut host, listener) = saturated_host(wait_ms).await;
        let mut d = host.cache.lock().await.latest().unwrap().clone();
        d.activation_groups[0].eviction = protocol::ActivationGroupEviction::Lru {};
        d.instances[1] = member("resident");
        let resident = d.instances[1].app_id.clone();
        let slot = host.slot_for(&resident).await.unwrap();
        host.state
            .put_record(instance_record(|r| {
                r.app_id = resident.clone();
                r.host_port = Some(slot.host_port);
                r.guest_ipv4 = Some(slot.guest_ipv4);
                r.state = protocol::InstanceState::Running;
                r.on_request = true;
                r.started_at = Some(protocol::Timestamp::from_epoch_ms(1));
                r.health.ever_healthy = true;
                r.health.ready_at = Some(protocol::Timestamp::from_epoch_ms(2));
            }))
            .await;
        host.cache.lock().await.accept(d);
        let live = Arc::new(AtomicBool::new(true));
        let mut vms = MockVmm::new();
        let current = live.clone();
        vms.expect_statuses().returning(move |apps| {
            apps.iter()
                .map(|app| {
                    (
                        app.clone(),
                        VmStatus {
                            active: app == &resident && current.load(Ordering::SeqCst),
                            ..Default::default()
                        },
                    )
                })
                .collect()
        });
        let outgoing = live.clone();
        vms.expect_sleep()
            .times(usize::from(budget >= 256))
            .returning(move |_| {
                if refuse_sleep {
                    return Err(VmError::SleepRefused {
                        reason: "disk full".into(),
                    });
                }
                assert!(outgoing.swap(false, Ordering::SeqCst));
                Ok(())
            });
        vms.expect_wake()
            .times(usize::from(budget >= 256 && !refuse_sleep))
            .returning(move |_| {
                assert!(!live.load(Ordering::SeqCst));
                Ok(())
            });
        let inner = Arc::get_mut(&mut host.host).unwrap();
        inner.guest_memory_mib = budget;
        inner.vms = Arc::new(vms);
        (host, listener)
    }

    #[tokio::test]
    async fn zero_wait_still_exchanges_an_idle_resident_and_uses_its_released_memory() {
        use crate::ports::Waker;
        let (host, _listener) = rotating_host(0, 256, false).await;
        let waker = crate::domain::waker::AppWaker::new(host.arc().clone());
        let id = crate::test_support::app_id();
        waker.wake(&id).await.unwrap();
        assert_eq!(
            host.state
                .record(&AppId::parse("resident").unwrap())
                .await
                .unwrap()
                .state,
            protocol::InstanceState::Idle
        );
        assert!(!host.state.has_guest_start(&id));
        assert!(host.state.waiting.lines().is_empty());
    }

    #[tokio::test]
    async fn a_failed_exchange_or_insufficient_memory_never_starts_the_successor() {
        use crate::ports::Waker;
        for (budget, refuse) in [(255, false), (256, true)] {
            let (host, _listener) = rotating_host(0, budget, refuse).await;
            let waker = crate::domain::waker::AppWaker::new(host.arc().clone());
            let id = crate::test_support::app_id();
            let refusal = waker.wake(&id).await.unwrap_err();
            if refuse {
                assert_eq!(refusal, expired());
            } else {
                assert_eq!(refusal, WakeRefusal::NoRoom { shortfall_mib: 1 });
            }
            assert_eq!(
                host.state
                    .record(&AppId::parse("resident").unwrap())
                    .await
                    .unwrap()
                    .state,
                protocol::InstanceState::Running
            );
            assert!(!host.state.has_guest_start(&id));
        }
    }

    #[tokio::test]
    async fn the_idle_deadline_can_release_a_waiter_without_another_capacity_change() {
        use crate::ports::Waker;
        const MIN_IDLE_MS: u64 = 150;
        let (host, _listener) = rotating_host(5_000, 256, false).await;
        let mut desired = host.cache.lock().await.latest().unwrap().clone();
        desired.activation_groups[0].constraints.min_idle_ms = MIN_IDLE_MS;
        host.cache.lock().await.accept(desired);
        let waker = crate::domain::waker::AppWaker::new(host.arc().clone());
        let started = crate::clock::now_ms();
        host.state
            .mark_active(&AppId::parse("resident").unwrap(), started)
            .await;
        let id = crate::test_support::app_id();
        tokio::time::timeout(Duration::from_secs(3), waker.wake(&id))
            .await
            .unwrap()
            .unwrap();
        assert!(crate::clock::now_ms() - started >= MIN_IDLE_MS as i64);
    }

    #[tokio::test]
    async fn completion_of_an_http_request_rechecks_an_eligible_resident_without_a_tick() {
        use crate::ports::Waker;
        let (host, _listener) = rotating_host(10_000, 256, false).await;
        let open = host.metrics.proxy.open(&AppId::parse("resident").unwrap());
        let waker = crate::domain::waker::AppWaker::new(host.arc().clone());
        let id = crate::test_support::app_id();
        let mut wake = Box::pin(waker.wake(&id));
        assert!(futures::poll!(&mut wake).is_pending());
        tokio::time::timeout(Duration::from_secs(2), async {
            while host.state.waiting.lines().is_empty() {
                tokio::task::yield_now().await;
            }
            drop(host.state.transition(&id).await);
            assert!(futures::poll!(&mut wake).is_pending());
            drop(open);
            wake.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn growing_a_group_releases_one_shared_wake_without_a_reconcile_tick() {
        use crate::ports::{VmCall, Waker};
        use crate::test_support::app_id;
        let (host, _listener) = saturated_host(10_000).await;
        let waker = crate::domain::waker::AppWaker::new(host.arc().clone());
        let id = app_id();
        let mut request = Box::pin(waker.wake(&id));
        assert!(futures::poll!(&mut request).is_pending());
        let mut follower = Box::pin(waker.wake(&id));
        assert!(futures::poll!(&mut follower).is_pending());
        tokio::time::timeout(Duration::from_secs(2), async {
            while host.state.waiting.lines().is_empty() {
                tokio::task::yield_now().await;
            }
            drop(host.state.transition(&id).await);
            assert!(host.vms.calls().is_empty());
            let mut desired = host.cache.lock().await.latest().unwrap().clone();
            desired.activation_groups[0].max_active = 2.try_into().unwrap();
            host.cache.lock().await.accept(desired);
            drop(request);
            follower.await.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(host.vms.calls(), vec![VmCall::Wake]);
        assert!(host.state.waiting.lines().is_empty());
    }

    #[tokio::test]
    async fn group_timeouts_release_the_queue_and_never_consume_boot_capacity() {
        use crate::ports::Waker;
        for wait_ms in [0, 1000] {
            let (host, _listener) = saturated_host(wait_ms).await;
            let waker = crate::domain::waker::AppWaker::new(host.arc().clone());
            tokio::time::pause();
            let now = Instant::now();
            let result = waker.wake(&crate::test_support::app_id()).await;
            assert_eq!(result, Err(expired()));
            let refusal = host
                .state
                .record(&crate::test_support::app_id())
                .await
                .unwrap()
                .last_activation_refusal
                .unwrap();
            assert_eq!(refusal.reason, protocol::ActivationRefusalReason::GroupTimeout);
            let deadline = Duration::from_millis(wait_ms);
            // The paused clock can land on the following millisecond of Tokio's timer wheel.
            assert!((deadline..=deadline + Duration::from_millis(1)).contains(&now.elapsed()));
            tokio::time::resume();
            assert!(host.state.waiting.lines().is_empty());
            assert!(host.vms.calls().is_empty());
        }
    }

    #[tokio::test]
    async fn cancelling_the_only_request_gives_back_its_place_in_line() {
        use crate::ports::Waker;
        let (host, _listener) = saturated_host(10_000).await;
        let waker = crate::domain::waker::AppWaker::new(host.arc().clone());
        let id = crate::test_support::app_id();
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut request = Box::pin(waker.wake(&id));
            assert!(futures::poll!(&mut request).is_pending());
            while host.state.waiting.lines().is_empty() {
                tokio::task::yield_now().await;
            }
            drop(request);
            while !host.state.waiting.lines().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(host.vms.calls().is_empty());
    }
}
