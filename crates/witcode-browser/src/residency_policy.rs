//! Residency budget policy ported from WitCode's `browserTabResidencyPolicy.ts` and
//! `browserTabResidencyCoordinator.ts` (`BROWSER_TAB_LIMIT`, protection and victim selection).
//!
//! The logical tab budget is evaluated per trusted window and counts logical shells, including
//! tabs whose guest is detached (`Suspended`) as well as every other residency rank. Upstream
//! `selectBrowserTabLimitVictim` filters only by window before comparing the candidate count to
//! the limit, so suspended shells remain part of the per-window count and can themselves be
//! selected as an unprotected victim.
//!
//! Protection mirrors upstream `isBrowserTabResidencyProtected`: `LiveVisible`, `SuspendPending`
//! and `Restoring` are always protected, and any candidate with live user/runtime activity
//! (`selected`, `visible`, `operation_active`, `capture_active`, `audible`, `media_active`,
//! `loading`, `download_active`) is protected. `LiveBackground` and `Suspended` candidates are
//! eligible victims only when none of those protection conditions hold.
//!
//! Selection here is a pure query with no side effects on the host or residency state machine.
//! Upstream enforces the limit with a durable close (`closeTabForLimit` → `closeTabDurably`:
//! restore/recovery data, guest, then the logical tab shell), executed in a loop:
//!
//! ```text
//! while (victim = selectBrowserTabLimitVictim(...)) { durableClose(victim); }
//! ```
//!
//! Callers (S3) must implement victim handling as a durable close (which removes the logical tab
//! shell), never as `begin_suspend`: a suspended shell still counts toward the limit, so
//! suspending a victim does not reduce the budget and can never bring the window back to or below
//! the limit. Use [`select_limit_victims`] to obtain every victim needed in eviction order, or
//! call [`select_limit_victim`] in a loop that re-evaluates after each successful close and stops
//! when no eligible victim remains.

use std::cmp::Ordering;

use crate::residency::ResidencyState;
use crate::tabs::TabId;

/// Default logical tab limit per window (upstream `BROWSER_TAB_LIMIT`). `BrowserConfig.tab_limit`
/// may override it for tests or configuration.
pub const BROWSER_TAB_LIMIT: usize = 32;

/// Residency ranks that participate in the logical tab budget (`BrowserTabResidencyCandidate`
/// ranks). All five residency states participate, including `Suspended` shells whose guest is
/// detached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CandidateRank {
    LiveVisible,
    LiveBackground,
    SuspendPending,
    Suspended,
    Restoring,
}

impl CandidateRank {
    /// Maps one of the five [`ResidencyState`] values into a budget candidate rank.
    /// `Suspended` maps to [`CandidateRank::Suspended`] and stays in the budget count and
    /// victim pool.
    pub fn from_residency(state: ResidencyState) -> Self {
        match state {
            ResidencyState::LiveVisible { .. } => Self::LiveVisible,
            ResidencyState::LiveBackground { .. } => Self::LiveBackground,
            ResidencyState::SuspendPending { .. } => Self::SuspendPending,
            ResidencyState::Suspended { .. } => Self::Suspended,
            ResidencyState::Restoring { .. } => Self::Restoring,
        }
    }
}

/// Snapshot of one logical tab considered by the budget policy.
///
/// Timestamp fields map directly from [`crate::tabs::BrowserTab`]: `opened_at_ms` from
/// `opened_at`, `last_selected_at_ms` from `last_selected_at` and `last_activity_ms` from the
/// caller-maintained activity clock (upstream `lastActivityAt`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidencyCandidate {
    pub tab_id: TabId,
    pub window_label: String,
    pub residency_rank: CandidateRank,
    pub selected: bool,
    pub visible: bool,
    pub current_task: bool,
    pub loading: bool,
    pub operation_active: bool,
    pub capture_active: bool,
    pub audible: bool,
    pub media_active: bool,
    pub download_active: bool,
    pub opened_at_ms: u64,
    pub last_selected_at_ms: Option<u64>,
    pub last_activity_ms: u64,
}

/// Upstream `isBrowserTabResidencyProtected`: tabs in a live-visible/transition rank or with live
/// user/runtime activity must never be evicted by the budget policy. `LiveBackground` and
/// `Suspended` tabs without activity are unprotected; `current_task` alone does not protect.
pub fn is_residency_protected(candidate: &ResidencyCandidate) -> bool {
    matches!(
        candidate.residency_rank,
        CandidateRank::LiveVisible | CandidateRank::SuspendPending | CandidateRank::Restoring
    ) || candidate.selected
        || candidate.visible
        || candidate.operation_active
        || candidate.capture_active
        || candidate.audible
        || candidate.media_active
        || candidate.loading
        || candidate.download_active
}

/// Upstream `selectBrowserTabLimitVictim` ordering: least recently active first, then least
/// recently selected (`None` sorts before any timestamp, matching `?? Number.NEGATIVE_INFINITY`),
/// then oldest opened, then a deterministic `tab_id` order (the Rust equivalent of
/// `localeCompare`, independent of the host locale).
fn compare_victims(left: &ResidencyCandidate, right: &ResidencyCandidate) -> Ordering {
    left.last_activity_ms
        .cmp(&right.last_activity_ms)
        .then_with(|| left.last_selected_at_ms.cmp(&right.last_selected_at_ms))
        .then_with(|| left.opened_at_ms.cmp(&right.opened_at_ms))
        .then_with(|| left.tab_id.as_str().cmp(right.tab_id.as_str()))
}

/// Selects every victim needed to bring `window_label` back to at most `limit` logical tabs, in
/// eviction order (least recently active first).
///
/// Mirrors upstream `selectBrowserTabLimitVictim` evaluated repeatedly: candidates are scoped to
/// `window_label`; when their total count (including `Suspended` shells) is at or below `limit`,
/// no victim is returned. Otherwise all unprotected candidates are ordered by
/// [`compare_victims`] and up to `excess` of them are returned; if fewer unprotected candidates
/// exist, all of them are returned and the window can only drop to a higher floor until some
/// protected tab becomes unprotected.
///
/// The caller must durable-close each returned tab (remove recovery data, guest and logical tab
/// shell) in order, stopping if a close fails and re-evaluating afterwards. Do not use
/// `begin_suspend` for limit victims: suspended shells keep counting toward the limit.
pub fn select_limit_victims(
    candidates: &[ResidencyCandidate],
    window_label: &str,
    limit: usize,
) -> Vec<TabId> {
    let window_candidates: Vec<&ResidencyCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.window_label == window_label)
        .collect();
    let excess = window_candidates.len().saturating_sub(limit);
    if excess == 0 {
        return Vec::new();
    }
    let mut eligible: Vec<&ResidencyCandidate> = window_candidates
        .into_iter()
        .filter(|candidate| !is_residency_protected(candidate))
        .collect();
    eligible.sort_by(|left, right| compare_victims(left, right));
    eligible
        .into_iter()
        .take(excess)
        .map(|candidate| candidate.tab_id.clone())
        .collect()
}

/// Picks the next tab to evict when `window_label` owns more logical tabs than `limit`.
///
/// Returns the first victim from [`select_limit_victims`] (oldest activity, then selection,
/// opening time and tab id). Callers must re-evaluate after each durable close and stop when no
/// eligible victim remains; see the module docs for the required durable-close loop.
pub fn select_limit_victim(
    candidates: &[ResidencyCandidate],
    window_label: &str,
    limit: usize,
) -> Option<TabId> {
    select_limit_victims(candidates, window_label, limit)
        .into_iter()
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab_id(raw: &str) -> TabId {
        TabId::new(raw).unwrap()
    }

    fn candidate(
        id: &str,
        window: &str,
        rank: CandidateRank,
        last_activity_ms: u64,
    ) -> ResidencyCandidate {
        ResidencyCandidate {
            tab_id: tab_id(id),
            window_label: window.to_owned(),
            residency_rank: rank,
            selected: false,
            visible: false,
            current_task: false,
            loading: false,
            operation_active: false,
            capture_active: false,
            audible: false,
            media_active: false,
            download_active: false,
            opened_at_ms: 0,
            last_selected_at_ms: None,
            last_activity_ms,
        }
    }

    type FlagSetter = fn(&mut ResidencyCandidate);
    type FlagCase = (&'static str, FlagSetter);

    fn protection_flags() -> [FlagCase; 8] {
        [
            ("selected", |c| c.selected = true),
            ("visible", |c| c.visible = true),
            ("loading", |c| c.loading = true),
            ("operation_active", |c| c.operation_active = true),
            ("capture_active", |c| c.capture_active = true),
            ("audible", |c| c.audible = true),
            ("media_active", |c| c.media_active = true),
            ("download_active", |c| c.download_active = true),
        ]
    }

    #[test]
    fn candidate_rank_maps_all_five_residency_states() {
        assert_eq!(BROWSER_TAB_LIMIT, 32);
        assert_eq!(
            CandidateRank::from_residency(ResidencyState::LiveVisible { generation: 0 }),
            CandidateRank::LiveVisible
        );
        assert_eq!(
            CandidateRank::from_residency(ResidencyState::LiveBackground {
                since_ms: 10,
                generation: 1
            }),
            CandidateRank::LiveBackground
        );
        assert_eq!(
            CandidateRank::from_residency(ResidencyState::SuspendPending {
                since_ms: 20,
                generation: 2
            }),
            CandidateRank::SuspendPending
        );
        assert_eq!(
            CandidateRank::from_residency(ResidencyState::Suspended {
                since_ms: 30,
                generation: 3
            }),
            CandidateRank::Suspended
        );
        assert_eq!(
            CandidateRank::from_residency(ResidencyState::Restoring {
                since_ms: 40,
                generation: 4
            }),
            CandidateRank::Restoring
        );
    }

    #[test]
    fn protection_matrix_matches_upstream_semantics() {
        let base = candidate("tab-base", "main", CandidateRank::LiveBackground, 1);
        assert!(!is_residency_protected(&base));

        // LiveBackground and Suspended are not inherently protected.
        for rank in [CandidateRank::LiveBackground, CandidateRank::Suspended] {
            let mut c = base.clone();
            c.residency_rank = rank;
            assert!(
                !is_residency_protected(&c),
                "rank {rank:?} is unprotected without activity"
            );
        }

        // LiveVisible, SuspendPending and Restoring are always protected, even without flags.
        for rank in [
            CandidateRank::LiveVisible,
            CandidateRank::SuspendPending,
            CandidateRank::Restoring,
        ] {
            let mut c = base.clone();
            c.residency_rank = rank;
            assert!(
                is_residency_protected(&c),
                "rank {rank:?} must be protected"
            );
        }

        // Each live activity flag protects an otherwise evictable candidate, including
        // Suspended shells.
        for (name, set_flag) in protection_flags() {
            let mut background = base.clone();
            set_flag(&mut background);
            assert!(
                is_residency_protected(&background),
                "{name} must protect LiveBackground"
            );
            let mut suspended = base.clone();
            suspended.residency_rank = CandidateRank::Suspended;
            set_flag(&mut suspended);
            assert!(
                is_residency_protected(&suspended),
                "{name} must protect Suspended"
            );
        }

        // current_task alone does not protect; the upstream policy only protects live activity.
        let mut current_task = base.clone();
        current_task.current_task = true;
        assert!(!is_residency_protected(&current_task));
        current_task.residency_rank = CandidateRank::Suspended;
        assert!(!is_residency_protected(&current_task));
    }

    #[test]
    fn victim_selection_respects_limit_window_and_recent_activity_order() {
        // At or below the limit there is no victim.
        let two = vec![
            candidate("tab-b", "main", CandidateRank::LiveBackground, 30),
            candidate("tab-a", "main", CandidateRank::LiveBackground, 10),
        ];
        assert_eq!(select_limit_victim(&two, "main", 2), None);
        assert_eq!(select_limit_victim(&[], "main", 0), None);

        // Limit 2 with three background tabs evicts the least recently active tab regardless of
        // input order.
        let three = vec![
            candidate("tab-c", "main", CandidateRank::LiveBackground, 200),
            candidate("tab-a", "main", CandidateRank::LiveBackground, 50),
            candidate("tab-b", "main", CandidateRank::LiveBackground, 100),
        ];
        assert_eq!(
            select_limit_victim(&three, "main", 2),
            Some(tab_id("tab-a"))
        );

        // Refreshing tab-a's recent activity makes tab-b the next least recently active victim.
        let mut refreshed = three.clone();
        refreshed[1].last_activity_ms = 300;
        assert_eq!(
            select_limit_victim(&refreshed, "main", 2),
            Some(tab_id("tab-b"))
        );

        // Equal activity time breaks ties by stable tab_id order, not slice order.
        let tied = vec![
            candidate("tab-z", "main", CandidateRank::LiveBackground, 10),
            candidate("tab-m", "main", CandidateRank::LiveBackground, 10),
            candidate("tab-a", "main", CandidateRank::LiveBackground, 10),
        ];
        assert_eq!(select_limit_victim(&tied, "main", 2), Some(tab_id("tab-a")));
    }

    #[test]
    fn victim_ordering_tie_breaks_by_selection_then_opened_then_tab_id() {
        let base = candidate("tab-a", "main", CandidateRank::LiveBackground, 10);

        // Equal activity: `None` last-selected sorts before any selection timestamp, even when
        // the never-selected candidate was opened later.
        let never_selected = ResidencyCandidate {
            opened_at_ms: 900,
            ..base.clone()
        };
        let selected_early = ResidencyCandidate {
            tab_id: tab_id("tab-b"),
            opened_at_ms: 1,
            last_selected_at_ms: Some(1),
            ..base.clone()
        };
        let selected_late = ResidencyCandidate {
            tab_id: tab_id("tab-c"),
            opened_at_ms: 2,
            last_selected_at_ms: Some(5),
            ..base.clone()
        };
        let candidates = vec![
            selected_late.clone(),
            selected_early.clone(),
            never_selected.clone(),
        ];
        assert_eq!(
            select_limit_victim(&candidates, "main", 2),
            Some(never_selected.tab_id.clone())
        );
        // With all tabs selected, the least recent selection loses.
        let all_selected = vec![selected_late.clone(), selected_early.clone()];
        let mut with_extra = all_selected;
        with_extra.push(ResidencyCandidate {
            tab_id: tab_id("tab-a"),
            opened_at_ms: 0,
            last_selected_at_ms: Some(3),
            ..base.clone()
        });
        assert_eq!(
            select_limit_victim(&with_extra, "main", 2),
            Some(selected_early.tab_id.clone())
        );

        // Equal activity and selection: the oldest opened tab loses.
        let opened_early = ResidencyCandidate {
            tab_id: tab_id("tab-z"),
            opened_at_ms: 10,
            ..base.clone()
        };
        let opened_mid = ResidencyCandidate {
            tab_id: tab_id("tab-a"),
            opened_at_ms: 20,
            ..base.clone()
        };
        let opened_late = ResidencyCandidate {
            tab_id: tab_id("tab-m"),
            opened_at_ms: 30,
            ..base.clone()
        };
        let by_opened = vec![
            opened_late.clone(),
            opened_mid.clone(),
            opened_early.clone(),
        ];
        assert_eq!(
            select_limit_victim(&by_opened, "main", 2),
            Some(opened_early.tab_id.clone())
        );

        // Equal activity, selection and opened time: deterministic tab_id order wins.
        let by_tab_id = vec![
            ResidencyCandidate {
                tab_id: tab_id("tab-z"),
                ..base.clone()
            },
            ResidencyCandidate {
                tab_id: tab_id("tab-m"),
                ..base.clone()
            },
            ResidencyCandidate {
                tab_id: tab_id("tab-a"),
                ..base.clone()
            },
        ];
        assert_eq!(
            select_limit_victim(&by_tab_id, "main", 2),
            Some(tab_id("tab-a"))
        );
    }

    #[test]
    fn victim_selection_skips_protected_ranks_and_is_window_scoped() {
        // Oldest is LiveVisible: never selected; the eligible background tab wins instead.
        let mut candidates = vec![
            candidate("visible", "main", CandidateRank::LiveVisible, 1),
            candidate("selected", "main", CandidateRank::LiveBackground, 2),
            candidate("eligible", "main", CandidateRank::LiveBackground, 3),
        ];
        candidates[1].selected = true;
        assert_eq!(
            select_limit_victim(&candidates, "main", 2),
            Some(tab_id("eligible"))
        );

        // Each protection flag protects the oldest LiveBackground tab.
        for (name, set_flag) in protection_flags() {
            let mut cands = vec![
                candidate("oldest", "main", CandidateRank::LiveBackground, 1),
                candidate("next", "main", CandidateRank::LiveBackground, 2),
                candidate("newest", "main", CandidateRank::LiveBackground, 3),
            ];
            set_flag(&mut cands[0]);
            assert_eq!(
                select_limit_victim(&cands, "main", 2),
                Some(tab_id("next")),
                "{name} must protect the oldest tab"
            );
        }

        // Protected ranks are never eligible even when over the limit.
        let protected_ranks = vec![
            candidate("visible", "main", CandidateRank::LiveVisible, 1),
            candidate("pending", "main", CandidateRank::SuspendPending, 2),
            candidate("restoring", "main", CandidateRank::Restoring, 3),
        ];
        assert_eq!(select_limit_victim(&protected_ranks, "main", 2), None);
        let mut with_suspended = protected_ranks;
        with_suspended.push(candidate("suspended", "main", CandidateRank::Suspended, 4));
        assert_eq!(
            select_limit_victim(&with_suspended, "main", 3),
            Some(tab_id("suspended"))
        );

        // All candidates protected over the limit yields no victim.
        let protected = vec![
            candidate("p1", "main", CandidateRank::LiveBackground, 1),
            candidate("p2", "main", CandidateRank::LiveBackground, 2),
            candidate("p3", "main", CandidateRank::SuspendPending, 3),
        ];
        let mut protected = protected;
        protected[0].selected = true;
        protected[1].visible = true;
        assert_eq!(select_limit_victim(&protected, "main", 2), None);

        // Another window's older candidate neither counts toward this window's limit nor gets
        // picked for this window.
        let other_old = candidate("other", "win2", CandidateRank::LiveBackground, 1);
        let mut mixed = vec![
            candidate("m1", "main", CandidateRank::LiveBackground, 100),
            candidate("m2", "main", CandidateRank::LiveBackground, 200),
            other_old,
        ];
        assert_eq!(select_limit_victim(&mixed, "main", 2), None);
        mixed.push(candidate("m3", "main", CandidateRank::LiveBackground, 150));
        assert_eq!(select_limit_victim(&mixed, "main", 2), Some(tab_id("m1")));
        assert_eq!(select_limit_victim(&mixed, "win3", 0), None);
    }

    #[test]
    fn suspended_tabs_count_toward_budget_and_are_eligible_victims() {
        // `limit` live tabs plus one suspended shell still exceeds the budget; the oldest
        // unprotected suspended shell is selected as the victim.
        let mixed = vec![
            candidate("live-1", "main", CandidateRank::LiveBackground, 100),
            candidate("live-2", "main", CandidateRank::LiveBackground, 200),
            candidate("suspended", "main", CandidateRank::Suspended, 1),
        ];
        assert_eq!(
            select_limit_victim(&mixed, "main", 2),
            Some(tab_id("suspended"))
        );
        assert_eq!(
            select_limit_victims(&mixed, "main", 2),
            vec![tab_id("suspended")]
        );

        // A protected suspended tab stays protected; the next oldest eligible tab is chosen.
        let mut protected_suspended = mixed.clone();
        protected_suspended[2].audible = true;
        assert_eq!(
            select_limit_victim(&protected_suspended, "main", 2),
            Some(tab_id("live-1"))
        );
        let mut media_suspended = mixed.clone();
        media_suspended[2].media_active = true;
        assert_eq!(
            select_limit_victim(&media_suspended, "main", 2),
            Some(tab_id("live-1"))
        );

        // Purely suspended tabs over the limit also yield victims in oldest-first order.
        let suspended = vec![
            candidate("s-3", "main", CandidateRank::Suspended, 30),
            candidate("s-1", "main", CandidateRank::Suspended, 10),
            candidate("s-2", "main", CandidateRank::Suspended, 20),
        ];
        assert_eq!(
            select_limit_victim(&suspended, "main", 2),
            Some(tab_id("s-1"))
        );
        assert_eq!(
            select_limit_victims(&suspended, "main", 1),
            vec![tab_id("s-1"), tab_id("s-2")]
        );

        // Default limit: 32 live background tabs plus one suspended shell gives the suspended
        // shell (oldest activity) as the victim.
        let mut at_limit: Vec<ResidencyCandidate> = (0..BROWSER_TAB_LIMIT)
            .map(|index| {
                candidate(
                    &format!("tab-{index:02}"),
                    "main",
                    CandidateRank::LiveBackground,
                    index as u64 + 100,
                )
            })
            .collect();
        assert_eq!(
            select_limit_victim(&at_limit, "main", BROWSER_TAB_LIMIT),
            None
        );
        at_limit.push(candidate(
            "suspended-oldest",
            "main",
            CandidateRank::Suspended,
            1,
        ));
        assert_eq!(
            select_limit_victim(&at_limit, "main", BROWSER_TAB_LIMIT),
            Some(tab_id("suspended-oldest"))
        );
    }

    #[test]
    fn select_limit_victims_returns_ordered_victims_and_durable_close_restores_limit() {
        // Five tabs, limit 2: three victims in eviction order.
        let candidates = vec![
            candidate("tab-50", "main", CandidateRank::LiveBackground, 50),
            candidate("tab-10", "main", CandidateRank::LiveBackground, 10),
            candidate("tab-40", "main", CandidateRank::LiveBackground, 40),
            candidate("tab-20", "main", CandidateRank::LiveBackground, 20),
            candidate("tab-30", "main", CandidateRank::LiveBackground, 30),
        ];
        assert_eq!(
            select_limit_victims(&candidates, "main", 2),
            vec![tab_id("tab-10"), tab_id("tab-20"), tab_id("tab-30")]
        );
        assert!(select_limit_victims(&candidates, "main", 5).is_empty());

        // Simulated durable close loop: protected tabs stay, the oldest suspended/background
        // shells are removed until the window is back at the limit.
        let mut mixed = vec![
            candidate("visible-1", "main", CandidateRank::LiveVisible, 1),
            candidate("visible-2", "main", CandidateRank::LiveVisible, 2),
            candidate("suspended-1", "main", CandidateRank::Suspended, 3),
            candidate("background-1", "main", CandidateRank::LiveBackground, 4),
            candidate("suspended-2", "main", CandidateRank::Suspended, 5),
        ];
        let mut closed = Vec::new();
        while mixed.len() > 2 {
            let Some(victim) = select_limit_victim(&mixed, "main", 2) else {
                break;
            };
            mixed.retain(|candidate| candidate.tab_id != victim);
            closed.push(victim);
        }
        assert_eq!(
            closed,
            vec![
                tab_id("suspended-1"),
                tab_id("background-1"),
                tab_id("suspended-2")
            ]
        );
        assert_eq!(mixed.len(), 2);
        assert_eq!(select_limit_victim(&mixed, "main", 2), None);

        // Fewer unprotected candidates than excess: only the eligible ones are returned, and the
        // window cannot drop below the protected floor.
        let protected_floor = vec![
            candidate("v1", "main", CandidateRank::LiveVisible, 1),
            candidate("v2", "main", CandidateRank::LiveVisible, 2),
            candidate("s1", "main", CandidateRank::Suspended, 3),
            candidate("s2", "main", CandidateRank::Suspended, 4),
        ];
        assert_eq!(
            select_limit_victims(&protected_floor, "main", 1),
            vec![tab_id("s1"), tab_id("s2")]
        );
        let mut protected_floor = protected_floor;
        protected_floor.retain(|candidate| candidate.residency_rank == CandidateRank::LiveVisible);
        assert_eq!(protected_floor.len(), 2);
        assert_eq!(select_limit_victim(&protected_floor, "main", 1), None);
    }

    #[test]
    fn default_browser_tab_limit_applies_when_exceeded() {
        let mut candidates: Vec<ResidencyCandidate> = (0..BROWSER_TAB_LIMIT)
            .map(|index| {
                candidate(
                    &format!("tab-{index:02}"),
                    "main",
                    CandidateRank::LiveBackground,
                    index as u64 + 100,
                )
            })
            .collect();
        assert_eq!(
            select_limit_victim(&candidates, "main", BROWSER_TAB_LIMIT),
            None
        );
        candidates.push(candidate(
            "tab-oldest",
            "main",
            CandidateRank::LiveBackground,
            1,
        ));
        assert_eq!(
            select_limit_victim(&candidates, "main", BROWSER_TAB_LIMIT),
            Some(tab_id("tab-oldest"))
        );
    }
}
