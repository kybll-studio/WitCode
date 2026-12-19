//! sessions-index topic schemas and projection (`sessions-index.ts`,
//! `sessions-index-workflow-activity.ts`, `sessions-index-projection.ts`).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::constants::SESSION_WORKFLOW_ACTIVITY_MAX_RUNS;
use crate::snapshot::workflow_runs::{
    WorkflowRunActorStatus, WorkflowRunHoleState, WorkflowRunNodePhase, WorkflowRunState,
    WorkflowRunStatus, WorkflowRunsState, MAX_PHASES,
};
use crate::snapshot::{
    BackgroundWorkKind, BackgroundWorkSummary, ConversationSnapshot, GoalStatus,
    InteractionAutoResolution, InteractionKind, InteractionPayload, SessionPhase, TitleSource,
};

pub const MAX_PHASE_NAME_LENGTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPendingInteractionSummary {
    pub interaction_id: String,
    pub kind: SessionPendingInteractionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resolution: Option<InteractionAutoResolution>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionPendingInteractionKind {
    Permission,
    UserInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingInteractionSummary {
    pub permission_count: i64,
    pub user_input_count: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionLastOutcome {
    Completed,
    Error,
    Interrupted,
}

// ── workflow activity ──

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionWorkflowPhaseStatus {
    Pending,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWorkflowPhaseSummary {
    pub name: String,
    pub status: SessionWorkflowPhaseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alongside: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hole: Option<SessionWorkflowPhaseHole>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionWorkflowPhaseHole {
    Open,
    Waiting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWorkflowRunSummary {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub status: WorkflowRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<crate::snapshot::workflow_runs::WorkflowRunStopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    pub phases: Vec<SessionWorkflowPhaseSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_phase: Option<String>,
    pub agents_working: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_hole: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWorkflowActivity {
    pub runs: Vec<SessionWorkflowRunSummary>,
}

pub fn is_session_workflow_run_live(status: WorkflowRunStatus) -> bool {
    matches!(
        status,
        WorkflowRunStatus::Pending | WorkflowRunStatus::Running
    )
}

fn is_run_node_running(node: &crate::snapshot::workflow_runs::WorkflowRunNode) -> bool {
    matches!(
        node.phase,
        WorkflowRunNodePhase::Executing
            | WorkflowRunNodePhase::Repairing
            | WorkflowRunNodePhase::Nudged
    )
}

fn phase_name_matches(station_name: &str, stamp: &str) -> bool {
    station_name == stamp
        || (station_name.len() >= MAX_PHASE_NAME_LENGTH && stamp.starts_with(station_name))
}

/// `deriveSessionWorkflowPhases`.
pub fn derive_session_workflow_phases(run: &WorkflowRunState) -> Vec<SessionWorkflowPhaseSummary> {
    let entered: HashSet<&str> = run
        .phases
        .as_ref()
        .map(|phases| phases.iter().map(|phase| phase.name.as_str()).collect())
        .unwrap_or_default();
    let current = run.current_phase.as_deref();
    let mut alongside: Option<&Vec<Vec<i64>>> = None;
    let mut hole_indexes: HashSet<i64> = HashSet::new();
    let waiting_names: HashSet<&str> = run
        .holes
        .as_ref()
        .map(|holes| {
            holes
                .iter()
                .filter(|hole| hole.state == WorkflowRunHoleState::Waiting)
                .map(|hole| hole.name.as_str())
                .collect()
        })
        .unwrap_or_default();
    let names: Vec<&str> = match &run.phase_names {
        Some(phase_names) if !phase_names.is_empty() => {
            alongside = run.phase_alongside.as_ref();
            if let Some(phase_holes) = &run.phase_holes {
                hole_indexes = phase_holes.iter().copied().collect();
            }
            phase_names.iter().map(String::as_str).collect()
        }
        _ => {
            let mut names: Vec<&str> = run
                .phases
                .as_ref()
                .map(|phases| phases.iter().map(|phase| phase.name.as_str()).collect())
                .unwrap_or_default();
            if let Some(current) = current {
                if !entered.contains(current) {
                    names.push(current);
                }
            }
            names
        }
    };
    let live = is_session_workflow_run_live(run.status);
    let burning: Vec<&str> = if live {
        run.nodes
            .iter()
            .filter(|node| is_run_node_running(node))
            .filter_map(|node| node.phase_name.as_deref())
            .collect()
    } else {
        Vec::new()
    };
    let emitted = names.len().min(MAX_PHASES);
    names
        .iter()
        .take(MAX_PHASES)
        .enumerate()
        .map(|(index, name)| {
            let is_current = *name == current.unwrap_or("\u{0}") && current.is_some();
            let was_entered = entered.contains(*name) || is_current;
            let burning_here = burning.iter().any(|stamp| phase_name_matches(name, stamp));
            let status = if live {
                if is_current || burning_here {
                    SessionWorkflowPhaseStatus::Running
                } else if was_entered {
                    SessionWorkflowPhaseStatus::Done
                } else {
                    SessionWorkflowPhaseStatus::Pending
                }
            } else {
                match run.status {
                    WorkflowRunStatus::Completed => {
                        if was_entered {
                            SessionWorkflowPhaseStatus::Done
                        } else {
                            SessionWorkflowPhaseStatus::Pending
                        }
                    }
                    WorkflowRunStatus::Errored => {
                        if is_current {
                            SessionWorkflowPhaseStatus::Failed
                        } else if was_entered {
                            SessionWorkflowPhaseStatus::Done
                        } else {
                            SessionWorkflowPhaseStatus::Pending
                        }
                    }
                    _ => {
                        if was_entered && !is_current {
                            SessionWorkflowPhaseStatus::Done
                        } else {
                            SessionWorkflowPhaseStatus::Pending
                        }
                    }
                }
            };
            let beside: Vec<i64> = alongside
                .and_then(|table| table.get(index))
                .map(|row| {
                    row.iter()
                        .copied()
                        .filter(|other| {
                            *other >= 0 && (*other as usize) < emitted && *other as usize != index
                        })
                        .collect()
                })
                .unwrap_or_default();
            let hole = if waiting_names.contains(*name) {
                Some(SessionWorkflowPhaseHole::Waiting)
            } else if hole_indexes.contains(&(index as i64)) {
                Some(SessionWorkflowPhaseHole::Open)
            } else {
                None
            };
            SessionWorkflowPhaseSummary {
                name: (*name).to_string(),
                status,
                alongside: if beside.is_empty() {
                    None
                } else {
                    Some(beside)
                },
                hole,
            }
        })
        .collect()
}

fn summarize_run(
    run: &WorkflowRunState,
    work: Option<&BackgroundWorkSummary>,
) -> SessionWorkflowRunSummary {
    let name = work
        .map(|work| work.title.trim().to_string())
        .filter(|title| !title.is_empty());
    let waiting_hole = if is_session_workflow_run_live(run.status) {
        run.holes.as_ref().and_then(|holes| {
            holes
                .iter()
                .find(|hole| hole.state == WorkflowRunHoleState::Waiting)
                .map(|hole| hole.name.clone())
        })
    } else {
        None
    };
    SessionWorkflowRunSummary {
        run_id: run.run_id.clone(),
        tool_call_id: run.tool_call_id.clone(),
        name,
        status: run.status,
        stop_reason: run.stop_reason,
        started_at: work.map(|work| work.started_at),
        phases: derive_session_workflow_phases(run),
        current_phase: run.current_phase.clone(),
        agents_working: run
            .actors
            .iter()
            .filter(|actor| actor.status == WorkflowRunActorStatus::Running)
            .count() as i64,
        waiting_hole,
    }
}

/// `deriveSessionWorkflowActivity`.
pub fn derive_session_workflow_activity(
    workflow_runs: Option<&WorkflowRunsState>,
    background_works: &[BackgroundWorkSummary],
) -> Option<SessionWorkflowActivity> {
    let runs = workflow_runs?.runs.as_slice();
    if runs.is_empty() {
        return None;
    }
    let work_by_run_id: HashMap<&str, &BackgroundWorkSummary> = background_works
        .iter()
        .filter(|work| work.kind == BackgroundWorkKind::Workflow)
        .map(|work| (work.work_id.as_str(), work))
        .collect();
    let mut live: Vec<SessionWorkflowRunSummary> = Vec::new();
    let mut settled: Vec<(SessionWorkflowRunSummary, i64, usize)> = Vec::new();
    for (index, run) in runs.iter().enumerate() {
        let work = work_by_run_id.get(run.run_id.as_str()).copied();
        let summary = summarize_run(run, work);
        if is_session_workflow_run_live(run.status) {
            live.push(summary);
        } else {
            let ended_at = work.and_then(|work| work.ended_at).unwrap_or(0);
            settled.push((summary, ended_at, index));
        }
    }
    settled.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| right.2.cmp(&left.2)));
    let runs = live
        .into_iter()
        .chain(settled.into_iter().map(|(summary, _, _)| summary))
        .take(SESSION_WORKFLOW_ACTIVITY_MAX_RUNS)
        .collect();
    Some(SessionWorkflowActivity { runs })
}

// ── session summary ──

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub session_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_source: Option<TitleSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<SessionLastOutcome>,
    pub phase: SessionPhase,
    pub session_ended: bool,
    pub has_background_work: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_compact_work: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_activity: Option<SessionWorkflowActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_interaction: Option<SessionPendingInteractionSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_interaction_summary: Option<PendingInteractionSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_status: Option<GoalStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_input_client_id: Option<String>,
    pub last_activity_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_assistant_preview: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionsIndexSnapshot {
    pub protocol_version: u8,
    pub workspace_id: String,
    pub log_epoch: String,
    pub sessions: Vec<SessionSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all_fields = "camelCase")]
#[allow(clippy::large_enum_variant)]
pub enum SessionsIndexDelta {
    #[serde(rename = "session.upserted")]
    SessionUpserted { session: SessionSummary },
    #[serde(rename = "session.removed")]
    SessionRemoved { session_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionsIndexReconcileParams {
    pub workspace_id: String,
    pub session_ids: Vec<String>,
}

impl SessionsIndexReconcileParams {
    pub fn validate(&self) -> Result<(), String> {
        if self.workspace_id.is_empty() {
            return Err("workspaceId must be non-empty".to_string());
        }
        if self.session_ids.len() > 256 {
            return Err("sessionIds max 256".to_string());
        }
        if self.session_ids.iter().any(|id| id.is_empty()) {
            return Err("sessionIds must be non-empty strings".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "exists", rename_all_fields = "camelCase")]
pub enum SessionsIndexReconcileEntry {
    #[serde(rename = "false")]
    Missing { session_id: String, deleted: bool },
    #[serde(rename = "true")]
    Exists {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<String>,
        deleted: bool,
        title: String,
        title_source: TitleSource,
        created_at: i64,
        updated_at: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_outcome: Option<SessionLastOutcome>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionsIndexReconcileResult {
    pub sessions: Vec<SessionsIndexReconcileEntry>,
}

/// `SessionSummaryDeriveExtra`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummaryDeriveExtra {
    pub workspace_id: String,
    pub created_at: i64,
    pub last_activity_at: i64,
    pub last_outcome: Option<SessionLastOutcome>,
    pub parent_session_id: Option<String>,
}

/// `deriveSessionSummary`.
pub fn derive_session_summary(
    snapshot: &ConversationSnapshot,
    extra: &SessionSummaryDeriveExtra,
) -> SessionSummary {
    const MAX_PREVIEW_CHARS: usize = 120;
    let mut last_assistant_preview: Option<String> = None;
    for row in snapshot.rows.window.iter().rev() {
        if let crate::rows::ConversationRow::AssistantText(row) = row {
            if !row.text.trim().is_empty() {
                last_assistant_preview = Some(row.text.chars().take(MAX_PREVIEW_CHARS).collect());
                break;
            }
        }
    }
    let has_background_work = snapshot
        .background_works
        .iter()
        .any(|work| work.status == crate::snapshot::BackgroundWorkStatus::Running);
    let active_input_client_id = snapshot
        .control
        .active_works
        .iter()
        .find(|work| work.kind == crate::snapshot::ActiveWorkKind::PrimaryTurn)
        .and_then(|work| work.client_id.clone())
        .filter(|id| !id.is_empty());
    let workflow_activity = derive_session_workflow_activity(
        snapshot.workflow_runs.as_ref(),
        &snapshot.background_works,
    );
    let pending = snapshot.pending_interactions.iter().find(|interaction| {
        matches!(
            interaction.kind,
            InteractionKind::Permission
                | InteractionKind::UserInput
                | InteractionKind::PluginInstall
        )
    });
    let permission_count = snapshot
        .pending_interactions
        .iter()
        .filter(|interaction| interaction.kind == InteractionKind::Permission)
        .count() as i64;
    let user_input_count = snapshot
        .pending_interactions
        .iter()
        .filter(|interaction| {
            matches!(
                interaction.kind,
                InteractionKind::UserInput | InteractionKind::PluginInstall
            )
        })
        .count() as i64;
    let pending_interaction = pending.and_then(|pending| {
        let (kind, tool_name) = match &pending.payload {
            InteractionPayload::Permission(payload) => (
                SessionPendingInteractionKind::Permission,
                Some(payload.tool_name.clone()),
            ),
            InteractionPayload::UserInput(payload) => (
                SessionPendingInteractionKind::UserInput,
                payload.tool_name.clone(),
            ),
            InteractionPayload::PluginInstall(_) => (
                SessionPendingInteractionKind::UserInput,
                Some("SuggestPluginInstall".to_string()),
            ),
            InteractionPayload::WorkspaceHookReview(_) => return None,
        };
        Some(SessionPendingInteractionSummary {
            interaction_id: pending.interaction_id.clone(),
            kind,
            tool_name: tool_name.filter(|name| !name.is_empty()),
            auto_resolution: pending.auto_resolution.clone(),
        })
    });
    SessionSummary {
        session_id: snapshot.session_id.clone(),
        workspace_id: extra.workspace_id.clone(),
        parent_session_id: extra.parent_session_id.clone(),
        title: snapshot.meta.title.clone(),
        title_source: Some(snapshot.meta.title_source),
        last_outcome: extra.last_outcome,
        phase: snapshot.control.phase,
        session_ended: snapshot.control.session_ended,
        has_background_work,
        has_compact_work: Some(
            snapshot
                .control
                .active_works
                .iter()
                .any(|work| work.kind == crate::snapshot::ActiveWorkKind::Compact),
        ),
        workflow_activity,
        pending_interaction,
        pending_interaction_summary: if permission_count > 0 || user_input_count > 0 {
            Some(PendingInteractionSummary {
                permission_count,
                user_input_count,
            })
        } else {
            None
        },
        goal_status: snapshot.goal.as_ref().map(|goal| goal.status),
        active_input_client_id,
        last_activity_at: extra.last_activity_at,
        last_assistant_preview,
        created_at: extra.created_at,
    }
}

fn json_equal<T: Serialize>(left: &T, right: &T) -> bool {
    serde_json::to_value(left).ok() == serde_json::to_value(right).ok()
}

/// `summariesEqual`.
pub fn summaries_equal(left: &SessionSummary, right: &SessionSummary) -> bool {
    left.session_id == right.session_id
        && left.workspace_id == right.workspace_id
        && left.parent_session_id == right.parent_session_id
        && left.title == right.title
        && left.title_source == right.title_source
        && left.last_outcome == right.last_outcome
        && left.phase == right.phase
        && left.session_ended == right.session_ended
        && left.has_background_work == right.has_background_work
        && left.has_compact_work.unwrap_or(false) == right.has_compact_work.unwrap_or(false)
        && json_equal(&left.workflow_activity, &right.workflow_activity)
        && json_equal(&left.pending_interaction, &right.pending_interaction)
        && left
            .pending_interaction_summary
            .map(|summary| summary.permission_count)
            == right
                .pending_interaction_summary
                .map(|summary| summary.permission_count)
        && left
            .pending_interaction_summary
            .map(|summary| summary.user_input_count)
            == right
                .pending_interaction_summary
                .map(|summary| summary.user_input_count)
        && left.goal_status == right.goal_status
        && left.active_input_client_id == right.active_input_client_id
        && left.last_activity_at == right.last_activity_at
        && left.last_assistant_preview == right.last_assistant_preview
        && left.created_at == right.created_at
}

/// `SessionsIndexProjection`.
#[derive(Debug, Clone)]
pub struct SessionsIndexProjection {
    pub workspace_id: String,
    pub log_epoch: String,
    summaries: indexmap_compat::OrderedMap<String, SessionSummary>,
}

/// Tiny insertion-ordered map (keeps first-insertion order, replacing in place).
mod indexmap_compat {
    #[derive(Debug, Clone)]
    pub struct OrderedMap<K, V> {
        entries: Vec<(K, V)>,
    }

    impl<K: PartialEq, V> Default for OrderedMap<K, V> {
        fn default() -> Self {
            Self {
                entries: Vec::new(),
            }
        }
    }

    impl<K: PartialEq, V> OrderedMap<K, V> {
        pub fn get(&self, key: &K) -> Option<&V> {
            self.entries
                .iter()
                .find(|(candidate, _)| candidate == key)
                .map(|(_, value)| value)
        }
        pub fn insert(&mut self, key: K, value: V) -> Option<V> {
            if let Some((_, existing)) = self
                .entries
                .iter_mut()
                .find(|(candidate, _)| candidate == &key)
            {
                return Some(std::mem::replace(existing, value));
            }
            self.entries.push((key, value));
            None
        }
        pub fn remove(&mut self, key: &K) -> Option<V> {
            let index = self
                .entries
                .iter()
                .position(|(candidate, _)| candidate == key)?;
            Some(self.entries.remove(index).1)
        }
        pub fn contains_key(&self, key: &K) -> bool {
            self.entries.iter().any(|(candidate, _)| candidate == key)
        }
        pub fn values(&self) -> impl Iterator<Item = &V> {
            self.entries.iter().map(|(_, value)| value)
        }
        pub fn len(&self) -> usize {
            self.entries.len()
        }
    }
}

impl SessionsIndexProjection {
    pub fn new(workspace_id: impl Into<String>, log_epoch: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            log_epoch: log_epoch.into(),
            summaries: indexmap_compat::OrderedMap::default(),
        }
    }

    /// `upsertFromConversation` with downgrade defenses.
    pub fn upsert_from_conversation(
        &mut self,
        snapshot: &ConversationSnapshot,
        extra: &SessionSummaryDeriveExtra,
    ) -> Vec<SessionsIndexDelta> {
        let mut summary = derive_session_summary(
            snapshot,
            &SessionSummaryDeriveExtra {
                workspace_id: self.workspace_id.clone(),
                ..extra.clone()
            },
        );
        let prev = self.summaries.get(&summary.session_id).cloned();
        if let Some(prev) = &prev {
            if (prev.title_source == Some(TitleSource::Custom)
                && summary.title_source != Some(TitleSource::Custom))
                || (summary.title.is_empty() && !prev.title.is_empty())
            {
                summary.title = prev.title.clone();
                summary.title_source = prev.title_source;
            }
            if prev.created_at > 0 && summary.created_at > prev.created_at {
                summary.created_at = prev.created_at;
            }
            if summary.last_assistant_preview.is_none() && prev.last_assistant_preview.is_some() {
                summary.last_assistant_preview = prev.last_assistant_preview.clone();
            }
            if summary.phase == SessionPhase::Draft && prev.phase != SessionPhase::Draft {
                summary.phase = prev.phase;
                summary.session_ended = prev.session_ended;
                if summary.goal_status.is_none() && prev.goal_status.is_some() {
                    summary.goal_status = prev.goal_status;
                }
            }
        }
        if let Some(prev) = &prev {
            if summaries_equal(prev, &summary) {
                return Vec::new();
            }
        }
        let session = summary.clone();
        self.summaries.insert(summary.session_id.clone(), summary);
        vec![SessionsIndexDelta::SessionUpserted { session }]
    }

    pub fn seed(&mut self, summary: SessionSummary) {
        self.summaries.insert(summary.session_id.clone(), summary);
    }

    pub fn insert_seed_if_missing(&mut self, summary: SessionSummary) -> Vec<SessionsIndexDelta> {
        if self.summaries.contains_key(&summary.session_id) {
            return Vec::new();
        }
        let session = summary.clone();
        self.summaries.insert(summary.session_id.clone(), summary);
        vec![SessionsIndexDelta::SessionUpserted { session }]
    }

    pub fn remove(&mut self, session_id: &str) -> Vec<SessionsIndexDelta> {
        if self.summaries.remove(&session_id.to_string()).is_none() {
            return Vec::new();
        }
        vec![SessionsIndexDelta::SessionRemoved {
            session_id: session_id.to_string(),
        }]
    }

    pub fn has(&self, session_id: &str) -> bool {
        self.summaries.contains_key(&session_id.to_string())
    }

    pub fn get(&self, session_id: &str) -> Option<&SessionSummary> {
        self.summaries.get(&session_id.to_string())
    }

    pub fn len(&self) -> usize {
        self.summaries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.summaries.len() == 0
    }

    pub fn get_snapshot(&self) -> SessionsIndexSnapshot {
        SessionsIndexSnapshot {
            protocol_version: 1,
            workspace_id: self.workspace_id.clone(),
            log_epoch: self.log_epoch.clone(),
            sessions: self.summaries.values().cloned().collect(),
        }
    }
}
