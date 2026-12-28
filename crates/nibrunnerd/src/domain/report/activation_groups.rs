use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use protocol::{
    ActivationGroupBlockedReason, ActivationGroupCapability, ActivationGroupConstraint,
    ActivationGroupEviction, ActivationGroupId, ActivationGroupPolicy, ActivationGroupScope, AppId,
    DesiredInstanceState, HostCapabilities, HostDesiredState, ReportedActivationGroup, Sha256Digest,
};

use crate::adapters::vm::VmStatus;
use crate::host::Host;

pub(super) fn capabilities(enabled: bool) -> HostCapabilities {
    HostCapabilities {
        activation_groups: Some(ActivationGroupCapability {
            version: NonZeroU32::MIN,
            enabled,
            scope: ActivationGroupScope::Host,
            policies: vec![
                ActivationGroupPolicy::Lru,
                ActivationGroupPolicy::Fifo,
                ActivationGroupPolicy::None,
            ],
            constraints: vec![
                ActivationGroupConstraint::MinIdleMs,
                ActivationGroupConstraint::MinResidencyMs,
            ],
        }),
    }
}

pub(super) async fn observe(
    host: &Host,
    accepted_digest: Option<&Sha256Digest>,
) -> Vec<ReportedActivationGroup> {
    let Some(accepted_digest) = accepted_digest else {
        return Vec::new();
    };
    let (desired, changed) = {
        let cache = host.cache.lock().await;
        let Some(desired) = cache
            .latest()
            .filter(|desired| !desired.activation_groups.is_empty())
        else {
            return Vec::new();
        };
        (desired.clone(), cache.watch())
    };
    // The accepted digest reaches the report before the cache is updated, and a revision can be reused.
    if !host
        .accepted_document()
        .await
        .is_some_and(|accepted| &accepted.digest == accepted_digest && accepted.desired == desired)
    {
        return Vec::new();
    }

    let members: Vec<_> = desired
        .instances
        .iter()
        .filter(|instance| instance.activation_group.is_some())
        .map(|instance| instance.app_id.clone())
        .collect();
    // A startup claim can turn into a live guest during the status read.
    let claims = members
        .iter()
        .filter(|app| host.state.has_guest_start(app))
        .collect();
    let statuses = host.vms.statuses(&members).await;
    let http = host.open_http_requests().await.unwrap_or_default();
    let cache = host.cache.lock().await;
    if changed.has_changed().unwrap_or(true) || cache.latest() != Some(&desired) {
        return Vec::new();
    }
    let waiting = host.state.waiting.snapshot(&desired.instances);
    let busy = desired
        .instances
        .iter()
        .filter(|member| {
            member.activation_group.is_some()
                && member.desired_state == DesiredInstanceState::OnRequest
                && (host.state.has_guest_activity(&member.app_id) || http.contains_key(&member.app_id))
        })
        .map(|member| &member.app_id)
        .collect();
    drop(cache);
    summarize(&desired, &claims, &statuses, waiting, &busy)
}

fn summarize(
    desired: &HostDesiredState,
    claims: &BTreeSet<&AppId>,
    statuses: &BTreeMap<AppId, VmStatus>,
    mut waiting: BTreeMap<ActivationGroupId, Vec<AppId>>,
    busy: &BTreeSet<&AppId>,
) -> Vec<ReportedActivationGroup> {
    let mut groups: BTreeMap<_, _> = desired
        .activation_groups
        .iter()
        .map(|group| {
            (
                &group.id,
                (
                    group.eviction,
                    ReportedActivationGroup {
                        id: group.id.clone(),
                        max_active: group.max_active,
                        pinned_app_ids: Vec::new(),
                        active_app_ids: Vec::new(),
                        reserved_app_ids: Vec::new(),
                        waiting_app_ids: waiting.remove(&group.id).unwrap_or_default(),
                        over_capacity: false,
                        blocked_reason: None,
                    },
                ),
            )
        })
        .collect();
    for member in &desired.instances {
        let Some((_, group)) = member.activation_group.as_ref().and_then(|id| groups.get_mut(id)) else {
            continue;
        };
        let app = &member.app_id;
        if member.desired_state == DesiredInstanceState::Running {
            group.pinned_app_ids.push(app.clone());
        }
        let status = statuses.get(app);
        if status.is_none() {
            group.blocked_reason = Some(ActivationGroupBlockedReason::UnknownOccupancy);
        }
        if status.is_some_and(|status| status.active) {
            group.active_app_ids.push(app.clone());
        } else if claims.contains(app) {
            group.reserved_app_ids.push(app.clone());
        }
    }
    groups
        .into_values()
        .map(|(eviction, mut group)| {
            group.over_capacity =
                group.active_app_ids.len() + group.reserved_app_ids.len() > group.max_active.get() as usize;
            group.blocked_reason = group
                .blocked_reason
                .or_else(|| capacity_blocker(&group, eviction, claims, busy));
            group
        })
        .collect()
}

fn capacity_blocker(
    group: &ReportedActivationGroup,
    eviction: ActivationGroupEviction,
    claims: &BTreeSet<&AppId>,
    busy: &BTreeSet<&AppId>,
) -> Option<ActivationGroupBlockedReason> {
    use ActivationGroupBlockedReason::{AllBusy, NoEviction, PinnedCapacity};

    let head = group.waiting_app_ids.first()?;
    if claims.contains(head) || group.active_app_ids.contains(head) {
        return None;
    }
    let capacity = group.max_active.get() as usize;
    let pinned: BTreeSet<_> = group.pinned_app_ids.iter().collect();
    if pinned.len() >= capacity {
        return Some(PinnedCapacity);
    }
    let mut unpinned_occupants = group
        .active_app_ids
        .iter()
        .chain(&group.reserved_app_ids)
        .filter(|app| !pinned.contains(app));
    if pinned.len() + unpinned_occupants.clone().count() < capacity {
        return None;
    }
    if matches!(eviction, ActivationGroupEviction::None {}) {
        return Some(NoEviction);
    }
    unpinned_occupants
        .all(|app| !claims.contains(app) && busy.contains(app))
        .then_some(AllBusy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use protocol::{ActivationGroup, DesiredInstance};

    use crate::config::ActivationGroupsConfig;

    fn group(id: &str, max_active: u32) -> ActivationGroup {
        ActivationGroup {
            id: ActivationGroupId::parse(id).unwrap(),
            max_active: NonZeroU32::new(max_active).unwrap(),
            eviction: ActivationGroupEviction::None {},
            constraints: Default::default(),
        }
    }

    fn member(name: &str, group: Option<&ActivationGroup>, state: DesiredInstanceState) -> DesiredInstance {
        desired_instance(|instance| {
            instance.app_id = AppId::parse(name).unwrap();
            instance.activation_group = group.map(|group| group.id.clone());
            instance.desired_state = state;
        })
    }

    #[test]
    fn live_guests_and_startup_claims_count_once_while_pinned_entitlements_count_separately() {
        use DesiredInstanceState::{OnRequest, Running};

        let main = group("main", 2);
        let other = group("other", 1);
        let live = member("live", Some(&main), Running);
        let pinned = member("pinned", Some(&main), Running);
        let reserved = member("reserved", Some(&main), OnRequest);
        let unknown = member("unknown", Some(&other), OnRequest);
        let ungrouped = member("ungrouped", None, Running);
        let desired = desired_state(|desired| {
            desired.activation_groups = vec![main, other];
            desired.instances = vec![
                live.clone(),
                pinned.clone(),
                reserved.clone(),
                unknown,
                ungrouped.clone(),
            ];
        });
        let claims = BTreeSet::from([&live.app_id, &reserved.app_id, &ungrouped.app_id]);
        let active = VmStatus {
            active: true,
            failed: true,
            ..Default::default()
        };
        let mut statuses = BTreeMap::from([
            (live.app_id.clone(), active),
            (pinned.app_id.clone(), VmStatus::default()),
            (reserved.app_id.clone(), VmStatus::default()),
            (ungrouped.app_id.clone(), active),
        ]);
        let reports = summarize(&desired, &claims, &statuses, BTreeMap::new(), &BTreeSet::new());
        assert_eq!(
            reports[0].pinned_app_ids,
            [live.app_id.clone(), pinned.app_id.clone()]
        );
        assert_eq!(reports[0].active_app_ids, std::slice::from_ref(&live.app_id));
        assert_eq!(
            reports[0].reserved_app_ids,
            std::slice::from_ref(&reserved.app_id)
        );
        assert!(!reports[0].over_capacity);
        assert_eq!(reports[0].blocked_reason, None);
        assert!(reports[1].active_app_ids.is_empty());
        assert!(reports[1].reserved_app_ids.is_empty());
        assert_eq!(
            reports[1].blocked_reason,
            Some(ActivationGroupBlockedReason::UnknownOccupancy)
        );

        statuses.insert(pinned.app_id, active);
        assert!(summarize(&desired, &claims, &statuses, BTreeMap::new(), &BTreeSet::new())[0].over_capacity);
    }

    #[tokio::test]
    async fn the_report_lists_current_queued_members_and_their_pinned_capacity_blocker() {
        let host = test_host().await;
        let group = group("main", 1);
        let pinned = member("pinned", Some(&group), DesiredInstanceState::Running);
        let first = member("z-first", Some(&group), DesiredInstanceState::OnRequest);
        let second = member("a-second", Some(&group), DesiredInstanceState::OnRequest);
        let accepted = accepted_document(desired_state(|desired| {
            desired.activation_groups = vec![group.clone()];
            desired.instances = vec![second.clone(), pinned.clone(), first.clone()];
        }));
        host.remember_accepted_document(&accepted).await.unwrap();
        host.cache.lock().await.accept(accepted.desired.clone());
        let settings = ActivationGroupsConfig {
            wait_timeout_ms: 500,
            max_waiting_per_group: 2.try_into().unwrap(),
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let first_ticket = host
            .state
            .waiting
            .join(&group.id, &first, settings, deadline)
            .unwrap();
        let _second_ticket = host
            .state
            .waiting
            .join(&group.id, &second, settings, deadline)
            .unwrap();
        let reports = observe(&host, Some(&accepted.digest)).await;
        assert_eq!(reports[0].waiting_app_ids, [first.app_id, second.app_id.clone()]);
        assert_eq!(reports[0].pinned_app_ids, [pinned.app_id]);
        assert!(reports[0].active_app_ids.is_empty());
        assert_eq!(
            reports[0].blocked_reason,
            Some(ActivationGroupBlockedReason::PinnedCapacity)
        );
        drop(first_ticket);
        assert_eq!(
            observe(&host, Some(&accepted.digest)).await[0].waiting_app_ids,
            [second.app_id]
        );
    }

    #[test]
    fn blocked_reasons_follow_current_capacity_and_confirmed_activity() {
        use ActivationGroupBlockedReason::{AllBusy, NoEviction, UnknownOccupancy};
        use DesiredInstanceState::OnRequest;

        let mut group = group("main", 2);
        let current = member("current", Some(&group), OnRequest);
        let peer = member("peer", Some(&group), OnRequest);
        let waiting = member("waiting", Some(&group), OnRequest);
        let mut statuses = BTreeMap::from([
            (
                current.app_id.clone(),
                VmStatus {
                    active: true,
                    ..Default::default()
                },
            ),
            (
                peer.app_id.clone(),
                VmStatus {
                    active: true,
                    ..Default::default()
                },
            ),
            (waiting.app_id.clone(), VmStatus::default()),
        ]);
        let observe = |group: &ActivationGroup,
                       statuses: &BTreeMap<AppId, VmStatus>,
                       claims: BTreeSet<&AppId>,
                       busy: BTreeSet<&AppId>| {
            let desired = desired_state(|desired| {
                desired.activation_groups = vec![group.clone()];
                desired.instances = vec![current.clone(), peer.clone(), waiting.clone()];
            });
            let queue = BTreeMap::from([(group.id.clone(), vec![waiting.app_id.clone()])]);
            summarize(&desired, &claims, statuses, queue, &busy)[0].blocked_reason
        };
        let no_claims = BTreeSet::new;
        let all_busy = || BTreeSet::from([&current.app_id, &peer.app_id]);
        assert_eq!(
            observe(&group, &statuses, no_claims(), all_busy()),
            Some(NoEviction)
        );
        group.eviction = ActivationGroupEviction::Fifo {};
        assert_eq!(observe(&group, &statuses, no_claims(), all_busy()), Some(AllBusy));
        assert_eq!(
            observe(&group, &statuses, no_claims(), BTreeSet::from([&current.app_id])),
            None
        );
        assert_eq!(
            observe(&group, &statuses, BTreeSet::from([&waiting.app_id]), all_busy()),
            None
        );
        statuses.insert(peer.app_id.clone(), VmStatus::default());
        assert_eq!(observe(&group, &statuses, no_claims(), all_busy()), None);
        statuses.remove(&peer.app_id);
        assert_eq!(
            observe(&group, &statuses, no_claims(), all_busy()),
            Some(UnknownOccupancy)
        );
    }

    #[tokio::test]
    async fn a_report_does_not_use_stale_group_membership_when_a_new_document_reuses_the_revision() {
        let host = test_host().await;
        let main = group("main", 1);
        let live = member("live", Some(&main), DesiredInstanceState::Running);
        let before = accepted_document(desired_state(|desired| {
            desired.activation_groups = vec![main];
            desired.instances = vec![live];
        }));
        host.remember_accepted_document(&before).await.unwrap();
        host.cache.lock().await.accept(before.desired.clone());
        let reports = observe(&host, Some(&before.digest)).await;
        assert_eq!(reports[0].max_active.get(), 1);

        let mut desired = before.desired;
        desired.activation_groups[0].max_active = NonZeroU32::new(2).unwrap();
        let after = accepted_document(desired);
        host.remember_accepted_document(&after).await.unwrap();
        assert!(observe(&host, Some(&after.digest)).await.is_empty());

        host.cache.lock().await.accept(after.desired);
        assert!(observe(&host, Some(&before.digest)).await.is_empty());
        let reports = observe(&host, Some(&after.digest)).await;
        assert_eq!(reports[0].max_active.get(), 2);
    }
}
