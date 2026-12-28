use protocol::{ActivationGroup, ActivationGroupEviction, AppId};

pub(crate) struct Candidate {
    pub(crate) app_id: AppId,
    pub(crate) activated_at_ms: i64,
    pub(crate) ready_at_ms: i64,
    pub(crate) last_used_at_ms: Option<i64>,
    pub(crate) retry_at_ms: Option<i64>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) victim: Option<AppId>,
    pub(crate) next_eligible_at_ms: Option<i64>,
}

pub(crate) fn select(
    group: &ActivationGroup,
    candidates: impl IntoIterator<Item = Candidate>,
    now_ms: i64,
) -> Selection {
    let order_by_last_use = match group.eviction {
        ActivationGroupEviction::Lru {} => true,
        ActivationGroupEviction::Fifo {} => false,
        ActivationGroupEviction::None {} => return Selection::default(),
    };
    let mut victim = None;
    let mut next_eligible_at_ms = None;
    for candidate in candidates {
        let last_used_at_ms = candidate.last_used_at_ms.unwrap_or(candidate.activated_at_ms);
        let (Some(idle_at_ms), Some(resident_at_ms)) = (
            last_used_at_ms.checked_add_unsigned(group.constraints.min_idle_ms),
            candidate
                .ready_at_ms
                .checked_add_unsigned(group.constraints.min_residency_ms),
        ) else {
            continue;
        };
        let eligible_at_ms = idle_at_ms
            .max(resident_at_ms)
            .max(candidate.retry_at_ms.unwrap_or(i64::MIN));
        if eligible_at_ms > now_ms {
            next_eligible_at_ms = Some(eligible_at_ms.min(next_eligible_at_ms.unwrap_or(i64::MAX)));
            continue;
        }
        let order_at_ms = if order_by_last_use {
            last_used_at_ms
        } else {
            candidate.activated_at_ms
        };
        let ranked = (order_at_ms, candidate.app_id);
        if victim.as_ref().is_none_or(|current| &ranked < current) {
            victim = Some(ranked);
        }
    }
    Selection {
        victim: victim.map(|(_, app_id)| app_id),
        next_eligible_at_ms,
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use protocol::{ActivationGroupConstraints, ActivationGroupId};

    use super::*;

    fn group(eviction: ActivationGroupEviction) -> ActivationGroup {
        ActivationGroup {
            id: ActivationGroupId::parse("group").unwrap(),
            max_active: NonZeroU32::MIN,
            eviction,
            constraints: ActivationGroupConstraints::default(),
        }
    }

    fn candidate(app: &str, activated_at_ms: i64, last_used_at_ms: Option<i64>) -> Candidate {
        Candidate {
            app_id: AppId::parse(app).unwrap(),
            activated_at_ms,
            ready_at_ms: activated_at_ms,
            last_used_at_ms,
            retry_at_ms: None,
        }
    }

    #[test]
    fn fifo_uses_activation_and_lru_uses_activation_only_without_completed_use() {
        let candidates = || [candidate("older", 10, Some(50)), candidate("unused", 30, None)];
        for (eviction, expected) in [
            (ActivationGroupEviction::Fifo {}, "older"),
            (ActivationGroupEviction::Lru {}, "unused"),
        ] {
            assert_eq!(
                select(&group(eviction), candidates(), 50).victim,
                Some(AppId::parse(expected).unwrap())
            );
        }
    }

    #[test]
    fn app_id_breaks_timestamp_ties_regardless_of_input_order() {
        for eviction in [ActivationGroupEviction::Lru {}, ActivationGroupEviction::Fifo {}] {
            for names in [["a", "z"], ["z", "a"]] {
                assert_eq!(
                    select(&group(eviction), names.map(|name| candidate(name, 10, None)), 10).victim,
                    Some(AppId::parse("a").unwrap())
                );
            }
        }
    }

    #[test]
    fn each_gate_must_expire_and_the_earliest_future_candidate_sets_the_deadline() {
        let mut group = group(ActivationGroupEviction::Lru {});
        group.constraints = ActivationGroupConstraints {
            min_idle_ms: 20,
            min_residency_ms: 30,
        };
        let candidates = || {
            [
                Candidate {
                    ready_at_ms: 30,
                    retry_at_ms: Some(65),
                    ..candidate("idle", 10, Some(50))
                },
                Candidate {
                    ready_at_ms: 45,
                    retry_at_ms: Some(65),
                    ..candidate("resident", 10, Some(25))
                },
                Candidate {
                    ready_at_ms: 30,
                    retry_at_ms: Some(80),
                    ..candidate("retry", 10, None)
                },
            ]
        };
        for (now_ms, expected_victim, expected_deadline) in [
            (69, None, Some(70)),
            (70, Some("idle"), Some(75)),
            (75, Some("resident"), Some(80)),
            (80, Some("retry"), None),
        ] {
            assert_eq!(
                select(&group, candidates(), now_ms),
                Selection {
                    victim: expected_victim.map(|app| AppId::parse(app).unwrap()),
                    next_eligible_at_ms: expected_deadline,
                }
            );
        }
    }

    #[test]
    fn disabled_eviction_produces_neither_a_victim_nor_a_deadline() {
        assert_eq!(
            select(
                &group(ActivationGroupEviction::None {}),
                [
                    candidate("eligible", 0, None),
                    Candidate {
                        retry_at_ms: Some(30),
                        ..candidate("later", 0, None)
                    },
                ],
                10,
            ),
            Selection::default()
        );
    }

    #[test]
    fn deadlines_keep_the_full_duration_and_skip_unrepresentable_times() {
        let mut group = group(ActivationGroupEviction::Fifo {});
        group.constraints.min_idle_ms = u64::MAX;
        let fits = || [candidate("fits", i64::MIN, None)];
        assert_eq!(
            select(&group, fits(), i64::MAX - 1),
            Selection {
                victim: None,
                next_eligible_at_ms: Some(i64::MAX),
            }
        );
        assert_eq!(
            select(&group, fits(), i64::MAX),
            Selection {
                victim: Some(AppId::parse("fits").unwrap()),
                next_eligible_at_ms: None,
            }
        );
        assert_eq!(
            select(&group, [candidate("overflow", i64::MIN + 1, None)], i64::MAX),
            Selection::default()
        );
    }
}
