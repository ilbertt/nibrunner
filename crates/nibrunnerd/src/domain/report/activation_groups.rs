use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use protocol::{
    ActivationGroupBlockedReason, ActivationGroupCapability, ActivationGroupConstraint,
    ActivationGroupPolicy, ActivationGroupScope, AppId, DesiredInstanceState, HostCapabilities,
    HostDesiredState, ReportedActivationGroup, Sha256Digest,
};

use crate::adapters::vm::VmStatus;
use crate::host::Host;

pub(super) fn capabilities() -> HostCapabilities {
    HostCapabilities {
        activation_groups: Some(ActivationGroupCapability {
            version: NonZeroU32::MIN,
            enabled: false,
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
    let cache = host.cache.lock().await;
    if changed.has_changed().unwrap_or(true) || cache.latest() != Some(&desired) {
        return Vec::new();
    }
    drop(cache);
    summarize(&desired, &claims, &statuses)
}

fn summarize(
    desired: &HostDesiredState,
    claims: &BTreeSet<&AppId>,
    statuses: &BTreeMap<AppId, VmStatus>,
) -> Vec<ReportedActivationGroup> {
    let mut groups: BTreeMap<_, _> = desired
        .activation_groups
        .iter()
        .map(|group| {
            (
                &group.id,
                ReportedActivationGroup {
                    id: group.id.clone(),
                    max_active: group.max_active,
                    pinned_app_ids: Vec::new(),
                    active_app_ids: Vec::new(),
                    reserved_app_ids: Vec::new(),
                    waiting_app_ids: Vec::new(),
                    over_capacity: false,
                    blocked_reason: None,
                },
            )
        })
        .collect();
    for member in &desired.instances {
        let Some(group) = member.activation_group.as_ref().and_then(|id| groups.get_mut(id)) else {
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
    for group in groups.values_mut() {
        group.over_capacity =
            group.active_app_ids.len() + group.reserved_app_ids.len() > group.max_active.get() as usize;
    }
    groups.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use protocol::{ActivationGroup, ActivationGroupEviction, ActivationGroupId, DesiredInstance};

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
        let reports = summarize(&desired, &claims, &statuses);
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
        assert!(summarize(&desired, &claims, &statuses)[0].over_capacity);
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
