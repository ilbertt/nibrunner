use std::collections::{BTreeMap, BTreeSet};

use protocol::{
    ActivationGroup, ActivationGroupEviction, AppId, DeploymentId, DesiredInstanceState, InstanceState,
};

use super::{hold_http, note_attempt, SLEEP_CONCURRENCY, SLEEP_RETRY};
use crate::domain::activation::eviction::{self, Candidate};
use crate::domain::activation::groups::Exchange;
use crate::domain::activation::SleepReason;
use crate::domain::backoff::backoff_delay_ms;
use crate::domain::metrics::sleep_wake::SleepOutcome;
use crate::domain::reconcile::instances::suspend_instance;
use crate::host::Host;
use crate::state::HostSnapshot;
use futures::StreamExt;

struct Pool {
    policy: ActivationGroup,
    members: BTreeMap<AppId, (DeploymentId, DesiredInstanceState)>,
    changed: tokio::sync::watch::Receiver<u64>,
}

struct Occupancy {
    occupied: BTreeSet<AppId>,
    dynamic: BTreeSet<AppId>,
}

impl Occupancy {
    fn needs_place(&self, group: &ActivationGroup, incoming: Option<&AppId>) -> bool {
        let limit = group.max_active.get() as usize;
        match incoming {
            None => self.occupied.len() > limit,
            Some(app) => self.occupied.len() == limit && !self.occupied.contains(app),
        }
    }
}

impl Pool {
    async fn occupancy(&self, host: &Host) -> Option<Occupancy> {
        let ids: Vec<_> = self.members.keys().cloned().collect();
        let claimed: BTreeSet<_> = ids.iter().filter(|id| host.state.has_guest_start(id)).collect();
        let statuses = host.vms.statuses(&ids).await;
        let mut occupied = BTreeSet::new();
        let mut dynamic = BTreeSet::new();
        for (app, (_, state)) in &self.members {
            let live = statuses.get(app)?.active;
            if *state == DesiredInstanceState::Running || live || claimed.contains(app) {
                occupied.insert(app.clone());
            }
            if live && *state == DesiredInstanceState::OnRequest && !claimed.contains(app) {
                dynamic.insert(app.clone());
            }
        }
        Some(Occupancy { occupied, dynamic })
    }

    async fn candidates(&self, host: &Host, incoming: Option<&AppId>) -> Option<BTreeSet<AppId>> {
        let occupancy = self.occupancy(host).await?;
        occupancy
            .needs_place(&self.policy, incoming)
            .then_some(occupancy.dynamic)
    }

    fn candidate(&self, host: &Host, snapshot: &HostSnapshot, app: &AppId) -> Option<Candidate> {
        let record = snapshot.records.get(app)?;
        let (deployment, state) = self.members.get(app)?;
        let traffic = host.metrics.proxy.of(app);
        if *state != DesiredInstanceState::OnRequest
            || record.deployment_id != *deployment
            || !record.on_request
            || !record.desired_running
            || record.stop_requested
            || record.state != InstanceState::Running
            || !record.health.ever_healthy
            || snapshot.snapshotting.contains(app)
            || host.state.has_guest_activity(app)
            || host.state.has_guest_start(app)
            || traffic.open != 0
            || host
                .customer_volumes
                .as_ref()
                .is_some_and(|volumes| volumes.migrating(app))
        {
            return None;
        }
        let activated_at_ms = record.started_at.as_ref()?.epoch_ms();
        let ready_at_ms = record.health.ready_at.as_ref()?.epoch_ms();
        let last_used_at_ms = traffic
            .last_completed_at_ms
            .filter(|at| *at >= activated_at_ms)
            .or_else(|| {
                snapshot
                    .last_active_at_ms
                    .get(app)
                    .copied()
                    .filter(|at| *at >= activated_at_ms)
            });
        let retry_at_ms = snapshot.failed_sleeps.get(app).and_then(|failed| {
            failed
                .last_attempt_at_ms
                .map(|at| at.saturating_add_unsigned(backoff_delay_ms(failed.attempts, &SLEEP_RETRY)))
        });
        Some(Candidate {
            app_id: app.clone(),
            activated_at_ms,
            ready_at_ms,
            last_used_at_ms,
            retry_at_ms,
        })
    }

    async fn reclaim(&self, host: &Host) -> bool {
        let Some(mut live) = self.candidates(host, None).await else {
            return false;
        };
        if host.refresh_http_metrics().await.is_err() {
            return false;
        }
        let mut snapshot = host.state.snapshot().await;
        loop {
            let candidates = live.iter().filter_map(|app| self.candidate(host, &snapshot, app));
            let selection = eviction::select(&self.policy, candidates, crate::clock::now_ms());
            let Some(app) = selection.victim else { return false };
            live.remove(&app);
            let _transition = host.state.transition(&app).await;
            if host.state.has_guest_activity(&app)
                || !matches!(host.cron_execution.busy(&app).await, Ok(false))
            {
                continue;
            }
            let Some(http) = hold_http(host, &app).await else {
                continue;
            };
            let Some(current) = self.candidates(host, None).await else {
                return false;
            };
            if !current.contains(&app) {
                continue;
            }
            if host.refresh_http_metrics().await.is_err() {
                return false;
            }
            snapshot = host.state.snapshot().await;
            let Some(mut candidate) = self.candidate(host, &snapshot, &app) else {
                continue;
            };
            // A request can finish after selection and before the worker grants the lease.
            // That can change the ranking even when the minimum idle time is zero.
            candidate.last_used_at_ms = candidate.last_used_at_ms.max(http.last_completed_request_ms());
            let peers = live
                .intersection(&current)
                .filter_map(|peer| self.candidate(host, &snapshot, peer));
            let ranked = eviction::select(
                &self.policy,
                std::iter::once(candidate).chain(peers),
                crate::clock::now_ms(),
            );
            if ranked.victim.as_ref() != Some(&app) {
                continue;
            }
            let Some(_exchange) = Exchange::claim(host, &self.policy.id, &app, &self.changed).await else {
                return false;
            };
            let outcome = suspend_instance(host, &app, SleepReason::GroupPressure).await;
            note_attempt(host, &app, outcome).await;
            if outcome == Some(SleepOutcome::Slept) {
                return true;
            }
        }
    }
}

fn pools(cache: &crate::desired::DesiredStateCache) -> Vec<Pool> {
    let Some(desired) = cache.latest() else {
        return Vec::new();
    };
    let mut pools: BTreeMap<_, _> = desired
        .activation_groups
        .iter()
        .filter(|group| !matches!(group.eviction, ActivationGroupEviction::None {}))
        .map(|group| {
            (
                &group.id,
                Pool {
                    policy: group.clone(),
                    members: BTreeMap::new(),
                    changed: cache.watch(),
                },
            )
        })
        .collect();
    if pools.is_empty() {
        return Vec::new();
    }
    for member in &desired.instances {
        if let Some(pool) = member.activation_group.as_ref().and_then(|id| pools.get_mut(id)) {
            pool.members.insert(
                member.app_id.clone(),
                (member.deployment_id.clone(), member.desired_state),
            );
        }
    }
    pools
        .into_values()
        .filter(|pool| pool.members.len() > pool.policy.max_active.get() as usize)
        .collect::<Vec<_>>()
}

pub(super) async fn reclaim_excess(host: &Host) {
    let pools = pools(&*host.cache.lock().await);
    futures::stream::iter(pools)
        .for_each_concurrent(SLEEP_CONCURRENCY, |pool| async move {
            if pool.reclaim(host).await {
                host.state.signal_refresh();
            }
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::vm::VmStatus;
    use crate::ports::VmCall;
    use crate::test_support::*;
    use protocol::{ActivationGroupConstraints, ActivationGroupId, Timestamp};
    use std::num::NonZeroU32;

    async fn group(kind: ActivationGroupEviction) -> TestHost {
        let host = test_host().await;
        let id = ActivationGroupId::parse("g").unwrap();
        let mut d = desired_state(|_| {});
        d.activation_groups.push(ActivationGroup {
            id: id.clone(),
            max_active: NonZeroU32::MIN,
            eviction: kind,
            constraints: ActivationGroupConstraints::default(),
        });
        for (name, state) in [
            ("pinned", DesiredInstanceState::Running),
            ("dynamic", DesiredInstanceState::OnRequest),
        ] {
            let app = AppId::parse(name).unwrap();
            let slot = host.slot_for(&app).await.unwrap();
            d.instances.push(desired_instance(|i| {
                i.app_id = app.clone();
                i.activation_group = Some(id.clone());
                i.desired_state = state;
            }));
            host.state
                .put_record(instance_record(|r| {
                    r.app_id = app.clone();
                    r.host_port = Some(slot.host_port);
                    r.guest_ipv4 = Some(slot.guest_ipv4);
                    r.on_request = state == DesiredInstanceState::OnRequest;
                    r.started_at = Some(Timestamp::from_epoch_ms(1));
                    r.health.ready_at = Some(Timestamp::from_epoch_ms(2));
                    r.health.ever_healthy = true;
                }))
                .await;
        }
        host.cache.lock().await.accept(d);
        host.vms.set_status(VmStatus {
            active: true,
            ..Default::default()
        });
        host
    }

    #[test]
    fn only_demand_for_a_new_member_needs_an_exchange_at_the_limit() {
        let mut group = ActivationGroup {
            id: ActivationGroupId::parse("g").unwrap(),
            max_active: NonZeroU32::new(2).unwrap(),
            eviction: ActivationGroupEviction::Lru {},
            constraints: ActivationGroupConstraints::default(),
        };
        let resident = app_id();
        let incoming = AppId::parse("incoming").unwrap();
        let occupied = Occupancy {
            occupied: BTreeSet::from([resident.clone(), AppId::parse("pinned").unwrap()]),
            dynamic: BTreeSet::from([resident.clone()]),
        };
        assert!(!occupied.needs_place(&group, None));
        assert!(!occupied.needs_place(&group, Some(&resident)));
        assert!(occupied.needs_place(&group, Some(&incoming)));
        group.max_active = NonZeroU32::new(3).unwrap();
        assert!(!occupied.needs_place(&group, Some(&incoming)));
        group.max_active = NonZeroU32::MIN;
        assert!(occupied.needs_place(&group, None));
        assert!(!occupied.needs_place(&group, Some(&incoming)));
    }

    #[tokio::test]
    async fn a_shrinking_group_waits_for_the_only_dynamic_member_to_finish() {
        let host = group(ActivationGroupEviction::Lru {}).await;
        let app = AppId::parse("dynamic").unwrap();
        let held = host.state.guest_activity(&app);
        reclaim_excess(&host).await;
        assert!(host.vms.calls().is_empty());
        drop(held);
        reclaim_excess(&host).await;
        assert_eq!(host.vms.calls(), vec![VmCall::Sleep]);
        assert_eq!(host.state.record(&app).await.unwrap().state, InstanceState::Idle);
        assert_eq!(
            host.state
                .record(&AppId::parse("pinned").unwrap())
                .await
                .unwrap()
                .state,
            InstanceState::Running
        );
    }

    #[tokio::test]
    async fn no_eviction_leaves_even_an_over_capacity_group_alone() {
        let host = group(ActivationGroupEviction::None {}).await;
        reclaim_excess(&host).await;
        assert!(host.vms.calls().is_empty());
    }

    #[tokio::test]
    async fn a_request_completed_during_selection_changes_lru_but_keeps_fifo_order() {
        for (policy, expected) in [
            (ActivationGroupEviction::Lru {}, "pinned"),
            (ActivationGroupEviction::Fifo {}, "dynamic"),
        ] {
            let host = group(policy).await;
            let id = AppId::parse("dynamic").unwrap();
            let peer = AppId::parse("pinned").unwrap();
            let mut d = host.cache.lock().await.latest().unwrap().clone();
            d.instances[0].desired_state = DesiredInstanceState::OnRequest;
            host.cache.lock().await.accept(d);
            host.state
                .update_record(&peer, |record| {
                    record.on_request = true;
                    record.started_at = Some(Timestamp::from_epoch_ms(3));
                    record.health.ready_at = Some(Timestamp::from_epoch_ms(4));
                })
                .await;
            let held = host.state.transition(&id).await;
            let mut reclaim = Box::pin(reclaim_excess(&host));
            assert!(futures::poll!(&mut reclaim).is_pending());
            drop(host.metrics.proxy.open(&id));
            drop(held);
            reclaim.await;
            assert_eq!(host.vms.calls(), vec![VmCall::Sleep]);
            assert_eq!(
                host.state
                    .record(&AppId::parse(expected).unwrap())
                    .await
                    .unwrap()
                    .state,
                InstanceState::Idle
            );
        }
    }

    #[tokio::test]
    async fn growing_a_group_while_a_victim_is_locked_cancels_the_sleep() {
        let host = group(ActivationGroupEviction::Fifo {}).await;
        let held = host.state.transition(&AppId::parse("dynamic").unwrap()).await;
        let mut reclaim = Box::pin(reclaim_excess(&host));
        assert!(futures::poll!(&mut reclaim).is_pending());
        let mut d = host.cache.lock().await.latest().unwrap().clone();
        d.activation_groups[0].max_active = NonZeroU32::new(2).unwrap();
        host.cache.lock().await.accept(d);
        drop(held);
        reclaim.await;
        assert!(host.vms.calls().is_empty());
    }
}
