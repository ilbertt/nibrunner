use std::collections::{BTreeMap, BTreeSet};

use crate::adapters::vm::VmStatus;
use crate::host::Host;
use crate::state::GuestActivity;
use protocol::{AppId, DesiredInstance, DesiredInstanceState};

#[derive(Default)]
pub(crate) struct Exchanges {
    groups: std::sync::Mutex<BTreeSet<protocol::ActivationGroupId>>,
}

impl Exchanges {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeSet<protocol::ActivationGroupId>> {
        self.groups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn holds(&self, wanted: &DesiredInstance) -> bool {
        wanted
            .activation_group
            .as_ref()
            .is_some_and(|group| self.lock().contains(group))
    }
}

pub(crate) struct Exchange<'a> {
    host: &'a Host,
    group: protocol::ActivationGroupId,
    victim: AppId,
}

impl<'a> Exchange<'a> {
    pub(crate) async fn claim(
        host: &'a Host,
        group: &protocol::ActivationGroupId,
        victim: &AppId,
        revision: &tokio::sync::watch::Receiver<u64>,
    ) -> Option<Self> {
        let gate = host.cache.lock().await.activation_gate(group);
        let _admission = gate.lock().await;
        let _cache = host.cache.lock().await;
        if revision.has_changed().unwrap_or(true) || !host.state.exchanges.lock().insert(group.clone()) {
            return None;
        }
        Some(Self {
            host,
            group: group.clone(),
            victim: victim.clone(),
        })
    }
}

impl Drop for Exchange<'_> {
    fn drop(&mut self) {
        self.host.state.exchanges.lock().remove(&self.group);
        self.host.state.waiting.notify(&self.victim);
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum Denial {
    #[error("the activation group has no free place")]
    Full,
    #[error("the requested deployment or its activation group changed")]
    Changed,
    #[error("the host could not verify activation group occupancy")]
    Unknown,
}

struct Check {
    limit: u32,
    members: Vec<AppId>,
    pinned: BTreeSet<AppId>,
}

impl Check {
    fn room(&self, claimed: &BTreeSet<&AppId>, statuses: &BTreeMap<AppId, VmStatus>) -> Result<(), Denial> {
        let mut free = self.limit;
        for member in &self.members {
            let status = statuses.get(member).ok_or(Denial::Unknown)?;
            if status.active || self.pinned.contains(member) || claimed.contains(member) {
                free = free.checked_sub(1).ok_or(Denial::Full)?;
            }
        }
        if free == 0 {
            Err(Denial::Full)
        } else {
            Ok(())
        }
    }
}

pub(crate) async fn reserve(host: &Host, wanted: &DesiredInstance) -> Result<GuestActivity, Denial> {
    let app = &wanted.app_id;
    let (check, gate, changed) = {
        let mut cache = host.cache.lock().await;
        let document = cache.latest();
        if wanted.activation_group.is_none() && document.is_none_or(|d| d.activation_groups.is_empty()) {
            return Ok(host.state.guest_start(app));
        }
        let desired = document.ok_or(Denial::Changed)?;
        let current = desired
            .instances
            .iter()
            .find(|i| i.app_id == *app)
            .ok_or(Denial::Changed)?;
        if current.deployment_id != wanted.deployment_id
            || current.desired_state != wanted.desired_state
            || current.activation_group != wanted.activation_group
        {
            return Err(Denial::Changed);
        }
        let Some(id) = &current.activation_group else {
            return Ok(host.state.guest_start(app));
        };
        let group = desired
            .activation_groups
            .iter()
            .find(|group| group.id == *id)
            .ok_or(Denial::Changed)?;
        let mut check = Check {
            limit: group.max_active.get(),
            members: Vec::new(),
            pinned: BTreeSet::new(),
        };
        for peer in &desired.instances {
            if peer.app_id == *app || peer.activation_group != wanted.activation_group {
                continue;
            }
            check.members.push(peer.app_id.clone());
            if wanted.desired_state != DesiredInstanceState::Running
                && peer.desired_state == DesiredInstanceState::Running
            {
                check.pinned.insert(peer.app_id.clone());
            }
        }
        // Subscribe under the cache lock so an old check cannot reinstate obsolete membership.
        host.state.waiting.follow_members(wanted, &check.members);
        let id = id.clone();
        (check, cache.activation_gate(&id), cache.watch())
    };

    // An in-flight launch can become a live VMM during the status read. Sample claims first
    // and count their union with live processes while competing checks in this group wait.
    let _checking = gate.lock().await;
    let claimed: BTreeSet<_> = check
        .members
        .iter()
        .filter(|app| host.state.has_guest_start(app))
        .collect();
    let statuses = host.vms.statuses(&check.members).await;
    let _cache = host.cache.lock().await;
    if changed.has_changed().unwrap_or(true) {
        return Err(Denial::Changed);
    }
    if host.state.exchanges.holds(wanted) || !host.state.waiting.may_start(wanted) {
        return Err(Denial::Full);
    }
    check.room(&claimed, &statuses)?;
    host.state.waiting.admitted(wanted);
    Ok(host.state.guest_start(app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use protocol::ActivationGroupId;

    fn member(name: &str) -> DesiredInstance {
        desired_instance(|instance| {
            instance.app_id = AppId::parse(name).unwrap();
            instance.activation_group = Some(ActivationGroupId::parse("one").unwrap());
            instance.desired_state = DesiredInstanceState::OnRequest;
        })
    }

    async fn configure(host: &Host, limit: u32, members: &[&DesiredInstance]) {
        host.cache.lock().await.accept(desired_state(|d| {
            d.activation_groups.push(
                serde_json::from_value(serde_json::json!({
                    "id":"one","maxActive":limit,"eviction":{"kind":"none"}
                }))
                .unwrap(),
            );
            d.instances = members.iter().map(|member| (*member).clone()).collect();
        }));
    }

    #[tokio::test]
    async fn an_exchange_owns_the_released_place_until_its_successor_is_reserved() {
        let host = test_host().await;
        let (victim, incoming, competitor) = (member("a"), member("b"), member("c"));
        configure(&host, 1, &[&victim, &incoming, &competitor]).await;
        let revision = host.cache.lock().await.watch();
        let id = incoming.activation_group.as_ref().unwrap();
        let switching = Exchange::claim(&host, id, &victim.app_id, &revision)
            .await
            .unwrap();
        assert!(Exchange::claim(&host, id, &victim.app_id, &revision)
            .await
            .is_none());
        assert_eq!(reserve(&host, &competitor).await.err(), Some(Denial::Full));
        let successor = host.state.guest_start(&incoming.app_id);
        drop(switching);
        assert_eq!(reserve(&host, &competitor).await.err(), Some(Denial::Full));
        drop(successor);
        assert!(reserve(&host, &competitor).await.is_ok());

        configure(&host, 2, &[&victim, &incoming, &competitor]).await;
        assert!(Exchange::claim(&host, id, &victim.app_id, &revision)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn simultaneous_starts_cannot_both_claim_the_last_place() {
        let host = test_host().await;
        let (a, b) = (member("a"), member("b"));
        configure(&host, 1, &[&a, &b]).await;
        let (first, second) = tokio::join!(reserve(&host, &a), reserve(&host, &b));
        assert_ne!(first.is_ok(), second.is_ok());
        assert_eq!(first.err().or(second.err()), Some(Denial::Full));
        assert!(reserve(&host, &b).await.is_ok());
    }

    #[tokio::test]
    async fn a_running_member_has_room_even_while_it_is_between_boots() {
        let host = test_host().await;
        let (mut pinned, b) = (member("pinned"), member("b"));
        pinned.desired_state = DesiredInstanceState::Running;
        configure(&host, 1, &[&b, &pinned]).await;
        assert_eq!(reserve(&host, &b).await.err(), Some(Denial::Full));
        assert!(reserve(&host, &pinned).await.is_ok());
        configure(&host, 2, &[&b, &pinned]).await;
        let _boot = host.state.guest_start(&pinned.app_id);
        host.vms.set_status(VmStatus {
            active: true,
            ..Default::default()
        });
        assert!(reserve(&host, &b).await.is_ok());
    }

    #[tokio::test]
    async fn a_group_edit_invalidates_a_waiting_check_and_counts_prior_launches() {
        let host = test_host().await;
        let (a, b) = (member("a"), member("b"));
        let _prior = host.state.guest_start(&a.app_id);
        configure(&host, 2, &[&a, &b]).await;
        let gate = host
            .cache
            .lock()
            .await
            .activation_gate(b.activation_group.as_ref().unwrap());
        let held = gate.lock().await;
        let mut waiting = Box::pin(reserve(&host, &b));
        assert!(futures::poll!(&mut waiting).is_pending());
        configure(&host, 1, &[&a, &b]).await;
        drop(held);
        assert_eq!(waiting.await.err(), Some(Denial::Changed));
        assert_eq!(reserve(&host, &b).await.err(), Some(Denial::Full));
    }

    #[tokio::test]
    async fn a_deferred_first_start_is_routable_and_unvalidated_until_it_can_boot() {
        use crate::domain::backoff::NO_START_ATTEMPTS;
        use crate::domain::reconcile::instances::{resume_instance, start_instance};
        use crate::domain::report::routes::renderable_routes;
        use crate::ports::{VmCall, VmError, WakeFailure, WakeOutcome, WakeRefusal};

        let host = test_host().await;
        let mut a = member("app-1");
        a.hostnames = vec![app_hostname()];
        let b = member("b");
        configure(&host, 1, &[&a, &b]).await;
        let occupied = reserve(&host, &b).await.unwrap();
        host.volumes.provision(&desired_volume(|_| {})).await.unwrap();
        for _ in 0..2 {
            start_instance(&host, &a).await;
            let record = host.state.record(&a.app_id).await.unwrap();
            assert!(record.is_activation_deferred());
            assert_eq!(record.start_attempts, NO_START_ATTEMPTS);
            assert!(record.validated_at.is_none());
            assert!(record.converged_at.is_none());
            assert_eq!(renderable_routes(&[record]).len(), 1);
        }
        assert!(matches!(
            resume_instance(&host, &a).await,
            Err(WakeRefusal::Failed {
                kind: WakeFailure::ActivationGroupFull,
                ..
            })
        ));
        assert!(host.vms.calls().is_empty());

        drop(occupied);
        host.vms.refuse_wake(VmError::SnapshotUnusable {
            reason: "first boot".into(),
        });
        assert_eq!(resume_instance(&host, &a).await.unwrap(), WakeOutcome::ColdBoot);
        let record = host.state.record(&a.app_id).await.unwrap();
        assert_eq!(record.pending_reason, None);
        assert!(record.validated_at.is_none());
        assert_eq!(record.start_attempts.attempts, 1);
        assert_eq!(host.vms.calls(), vec![VmCall::Wake, VmCall::Boot]);
        assert!(!host.state.has_guest_start(&a.app_id));
    }

    #[tokio::test]
    async fn a_larger_group_allows_the_next_pass_to_start_a_deferred_deployment() {
        use crate::domain::reconcile::instances::start_instance;
        let host = test_host().await;
        let a = member("app-1");
        let mut pinned = member("pinned");
        pinned.desired_state = DesiredInstanceState::Running;
        configure(&host, 1, &[&a, &pinned]).await;
        host.volumes.provision(&desired_volume(|_| {})).await.unwrap();
        start_instance(&host, &a).await;
        assert!(host
            .state
            .record(&a.app_id)
            .await
            .unwrap()
            .is_activation_deferred());
        configure(&host, 2, &[&a, &pinned]).await;
        start_instance(&host, &a).await;
        assert_eq!(host.vms.calls(), vec![crate::ports::VmCall::Boot]);
        assert_eq!(host.state.record(&a.app_id).await.unwrap().pending_reason, None);
    }

    #[test]
    fn a_live_process_holds_a_place_regardless_of_reported_health_and_missing_status_is_unknown() {
        let check = Check {
            limit: 1,
            members: vec![app_id()],
            pinned: BTreeSet::new(),
        };
        assert_eq!(
            check.room(&BTreeSet::new(), &BTreeMap::new()),
            Err(Denial::Unknown)
        );
        let statuses = BTreeMap::from([(
            app_id(),
            VmStatus {
                active: true,
                ..Default::default()
            },
        )]);
        assert_eq!(check.room(&BTreeSet::new(), &statuses), Err(Denial::Full));
    }
}
