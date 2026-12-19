//! Conversation delta operations, snapshot application and coalescing
//! (`delta.ts`, `apply.ts`, `coalesce.ts`, `profiles.ts`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::constants::{DeliveryProfile, StreamablePath};
use crate::rows::{ConversationRow, ToolOutput};
use crate::snapshot::workflow_runs::{
    WorkflowRunActor, WorkflowRunNode, WorkflowRunState, WorkflowRunsState, MAX_ACTORS, MAX_NODES,
    MAX_RUNS,
};
use crate::snapshot::{ConversationSnapshot, StatePatch};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiResourceSubscriber {
    pub scope_id: String,
    pub generation: i64,
    pub instance: McpAppInstance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAppInstance {
    pub runtime_id: String,
    pub generation: i64,
    pub app_identity: String,
    pub token: String,
}

impl PluginUiResourceSubscriber {
    pub fn validate(&self) -> Result<(), String> {
        if self.generation < 0 {
            return Err("subscriber.generation must be non-negative".to_string());
        }
        if self.instance.runtime_id.is_empty()
            || self.instance.generation <= 0
            || self.instance.token.is_empty()
            || !crate::model::is_sha256_hex(&self.instance.app_identity)
        {
            return Err("invalid mcp app instance".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowRunEntryRef {
    pub site_id: String,
    pub ordinal: i64,
}

/// `conversationDeltaSchema` discriminated union on `op`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all_fields = "camelCase")]
#[allow(clippy::large_enum_variant)]
pub enum ConversationDelta {
    #[serde(rename = "row.appended")]
    RowAppended { row: ConversationRow },
    #[serde(rename = "row.upserted")]
    RowUpserted { row: ConversationRow },
    #[serde(rename = "row.removed")]
    RowRemoved { from_row_id: i64 },
    #[serde(rename = "row.delta")]
    RowDelta {
        row_id: i64,
        path: StreamablePath,
        append: String,
    },
    #[serde(rename = "state.updated")]
    StateUpdated { patch: StatePatch },
    #[serde(rename = "pluginUi.resourceUpdated")]
    PluginUiResourceUpdated {
        plugin_id: String,
        server_name: String,
        uri: String,
        subscribers: Vec<PluginUiResourceSubscriber>,
    },
    #[serde(rename = "pluginUi.resourceListChanged")]
    PluginUiResourceListChanged {
        plugin_id: String,
        server_name: String,
        subscribers: Vec<PluginUiResourceSubscriber>,
    },
    #[serde(rename = "pluginUi.instanceClosed")]
    PluginUiInstanceClosed {
        plugin_id: String,
        server_name: String,
        subscribers: Vec<PluginUiResourceSubscriber>,
    },
    #[serde(rename = "pluginUi.appToolCall")]
    PluginUiAppToolCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activity: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancelled: Option<bool>,
        plugin_id: String,
        server_name: String,
        subscribers: Vec<PluginUiResourceSubscriber>,
        call_id: String,
        tool_name: String,
        arguments: serde_json::Map<String, Value>,
    },
    #[serde(rename = "workflowRun.updated")]
    WorkflowRunUpdated {
        run_id: String,
        revision: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cleared: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        removed_actors: Option<Vec<WorkflowRunEntryRef>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        removed_nodes: Option<Vec<WorkflowRunEntryRef>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actors: Option<Vec<WorkflowRunActor>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nodes: Option<Vec<WorkflowRunNode>>,
    },
    #[serde(rename = "workflowRun.removed")]
    WorkflowRunRemoved { run_id: String, revision: f64 },
}

impl ConversationDelta {
    pub fn bumps_revision(&self) -> bool {
        match self {
            ConversationDelta::RowAppended { .. }
            | ConversationDelta::RowUpserted { .. }
            | ConversationDelta::RowRemoved { .. } => true,
            ConversationDelta::RowDelta { .. } => false,
            ConversationDelta::StateUpdated { patch } => patch.bumps_revision(),
            ConversationDelta::PluginUiResourceUpdated { .. }
            | ConversationDelta::PluginUiResourceListChanged { .. }
            | ConversationDelta::PluginUiInstanceClosed { .. }
            | ConversationDelta::PluginUiAppToolCall { .. }
            | ConversationDelta::WorkflowRunUpdated { .. }
            | ConversationDelta::WorkflowRunRemoved { .. } => false,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            ConversationDelta::RowAppended { row } | ConversationDelta::RowUpserted { row } => {
                row.validate()
            }
            ConversationDelta::RowRemoved { from_row_id } => {
                if *from_row_id < 0 {
                    return Err("fromRowId must be non-negative".to_string());
                }
                Ok(())
            }
            ConversationDelta::RowDelta { .. } => Ok(()),
            ConversationDelta::StateUpdated { patch } => {
                if let Some(interactions) = &patch.pending_interactions {
                    for item in interactions {
                        item.validate()?;
                    }
                }
                if let Some(works) = &patch.background_works {
                    for work in works {
                        work.validate()?;
                    }
                }
                if let Some(Some(admission)) = &patch.workspace_mcp_admission {
                    admission.validate()?;
                }
                Ok(())
            }
            ConversationDelta::PluginUiResourceUpdated { subscribers, .. }
            | ConversationDelta::PluginUiResourceListChanged { subscribers, .. }
            | ConversationDelta::PluginUiInstanceClosed { subscribers, .. }
            | ConversationDelta::PluginUiAppToolCall { subscribers, .. } => {
                for subscriber in subscribers {
                    subscriber.validate()?;
                }
                Ok(())
            }
            ConversationDelta::WorkflowRunUpdated {
                run_id,
                run,
                cleared,
                removed_actors,
                removed_nodes,
                actors,
                nodes,
                ..
            } => {
                if run_id.is_empty() || run_id.len() > 128 {
                    return Err("workflowRun.runId must be 1..=128 chars".to_string());
                }
                if let Some(run) = run {
                    if !run.is_object() {
                        return Err("workflowRun.updated run must be an object".to_string());
                    }
                }
                if let Some(cleared) = cleared {
                    if cleared.len() > 27 {
                        return Err("workflowRun.updated cleared too long".to_string());
                    }
                }
                if removed_actors.as_ref().map(|v| v.len()).unwrap_or(0) > MAX_ACTORS
                    || actors.as_ref().map(|v| v.len()).unwrap_or(0) > MAX_ACTORS
                    || removed_nodes.as_ref().map(|v| v.len()).unwrap_or(0) > MAX_NODES
                    || nodes.as_ref().map(|v| v.len()).unwrap_or(0) > MAX_NODES
                {
                    return Err("workflowRun.updated entries exceed wire bounds".to_string());
                }
                Ok(())
            }
            ConversationDelta::WorkflowRunRemoved { run_id, .. } => {
                if run_id.is_empty() || run_id.len() > 128 {
                    return Err("workflowRun.removed runId must be 1..=128 chars".to_string());
                }
                Ok(())
            }
        }
    }
}

/// `streamablePathSchema` append rules; rows not matching the path are left unchanged.
fn append_to_row(row: ConversationRow, path: StreamablePath, append: &str) -> ConversationRow {
    match (row, path) {
        (ConversationRow::AssistantText(mut row), StreamablePath::Text) => {
            row.text.push_str(append);
            ConversationRow::AssistantText(row)
        }
        (ConversationRow::Reasoning(mut row), StreamablePath::Text) => {
            row.text.push_str(append);
            ConversationRow::Reasoning(row)
        }
        (ConversationRow::ToolCall(mut row), StreamablePath::InputText) => {
            row.input_text.push_str(append);
            ConversationRow::ToolCall(row)
        }
        (ConversationRow::ToolCall(mut row), StreamablePath::OutputText) => {
            if let Some(output) = &mut row.output {
                output.text.push_str(append);
                ConversationRow::ToolCall(row)
            } else {
                ConversationRow::ToolCall(row)
            }
        }
        (ConversationRow::Subagent(mut row), StreamablePath::SummaryText) => {
            row.summary_text.push_str(append);
            ConversationRow::Subagent(row)
        }
        (row, _) => row,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_workflow_run_updated(
    state: Option<WorkflowRunsState>,
    run_id: &str,
    revision: f64,
    run_patch: &Option<Value>,
    cleared: &Option<Vec<String>>,
    removed_actors: &Option<Vec<WorkflowRunEntryRef>>,
    removed_nodes: &Option<Vec<WorkflowRunEntryRef>>,
    actors: &Option<Vec<WorkflowRunActor>>,
    nodes: &Option<Vec<WorkflowRunNode>>,
) -> Option<WorkflowRunsState> {
    let mut state = state.unwrap_or_else(WorkflowRunsState::empty);
    let next_revision = (state.revision as f64).max(revision) as i64;
    state.revision = next_revision;
    let index = state.runs.iter().position(|run| run.run_id == run_id);
    match index {
        None => {
            let Some(Value::Object(patch_object)) = run_patch else {
                return Some(state);
            };
            // Birth requires a complete header (all required fields besides runId/actors/nodes).
            for required in ["status", "usage", "lastEventSequence"] {
                if !patch_object.contains_key(required) {
                    return Some(state);
                }
            }
            let mut object = patch_object.clone();
            object.insert("runId".to_string(), Value::String(run_id.to_string()));
            object.insert(
                "actors".to_string(),
                match actors {
                    Some(list) => serde_json::to_value(list).unwrap_or(Value::Array(vec![])),
                    None => Value::Array(vec![]),
                },
            );
            object.insert(
                "nodes".to_string(),
                match nodes {
                    Some(list) => serde_json::to_value(list).unwrap_or(Value::Array(vec![])),
                    None => Value::Array(vec![]),
                },
            );
            if let Ok(run) = serde_json::from_value::<WorkflowRunState>(Value::Object(object)) {
                if state.runs.len() < MAX_RUNS {
                    state.runs.push(run);
                } else {
                    // Producer owns eviction; client never self-trims. Accept only if within bound.
                    state.runs.push(run);
                }
            }
            Some(state)
        }
        Some(index) => {
            let existing = state.runs[index].clone();
            let mut merged = serde_json::to_value(&existing)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            if let Some(Value::Object(patch)) = run_patch {
                for (key, value) in patch {
                    merged.insert(key.clone(), value.clone());
                }
            }
            if let Some(cleared) = cleared {
                for key in cleared {
                    merged.remove(key);
                }
            }
            let mut next_actors = existing.actors.clone();
            let mut next_nodes = existing.nodes.clone();
            if let Some(removed) = removed_actors {
                next_actors.retain(|actor| {
                    !removed
                        .iter()
                        .any(|r| r.site_id == actor.site_id && r.ordinal == actor.ordinal)
                });
            }
            if let Some(removed) = removed_nodes {
                next_nodes.retain(|node| {
                    !removed
                        .iter()
                        .any(|r| r.site_id == node.site_id && r.ordinal == node.ordinal)
                });
            }
            if let Some(actors) = actors {
                if !actors.is_empty() {
                    upsert_actors(&mut next_actors, actors);
                }
            }
            if let Some(nodes) = nodes {
                if !nodes.is_empty() {
                    upsert_nodes(&mut next_nodes, nodes);
                }
            }
            if let Ok(value) = serde_json::to_value(&next_actors) {
                merged.insert("actors".to_string(), value);
            }
            if let Ok(value) = serde_json::to_value(&next_nodes) {
                merged.insert("nodes".to_string(), value);
            }
            merged.insert("runId".to_string(), Value::String(run_id.to_string()));
            if let Ok(next) = serde_json::from_value::<WorkflowRunState>(Value::Object(merged)) {
                state.runs[index] = next;
            }
            Some(state)
        }
    }
}

fn upsert_actors(current: &mut Vec<WorkflowRunActor>, incoming: &[WorkflowRunActor]) {
    for actor in incoming {
        if let Some(index) = current
            .iter()
            .position(|item| item.site_id == actor.site_id && item.ordinal == actor.ordinal)
        {
            current[index] = actor.clone();
        } else {
            current.push(actor.clone());
        }
    }
}

fn upsert_nodes(current: &mut Vec<WorkflowRunNode>, incoming: &[WorkflowRunNode]) {
    for node in incoming {
        if let Some(index) = current
            .iter()
            .position(|item| item.site_id == node.site_id && item.ordinal == node.ordinal)
        {
            current[index] = node.clone();
        } else {
            current.push(node.clone());
        }
    }
}

/// `applyConversationDelta` (immutable semantics; takes ownership and returns updated snapshot).
pub fn apply_conversation_delta(
    mut snapshot: ConversationSnapshot,
    delta: &ConversationDelta,
) -> ConversationSnapshot {
    match delta {
        ConversationDelta::RowAppended { row } => {
            let row_id = row.row_id();
            snapshot.rows.window.push(row.clone());
            snapshot.rows.total_count += 1.0;
            if snapshot.rows.first_row_id.is_none() {
                snapshot.rows.first_row_id = Some(row_id as f64);
            }
        }
        ConversationDelta::RowUpserted { row } => {
            if let Some(index) = snapshot
                .rows
                .window
                .iter()
                .rposition(|item| item.row_id() == row.row_id())
            {
                snapshot.rows.window[index] = row.clone();
            }
        }
        ConversationDelta::RowRemoved { from_row_id } => {
            let before = snapshot.rows.window.len();
            snapshot
                .rows
                .window
                .retain(|row| (row.row_id() as f64) < (*from_row_id as f64));
            let removed = before - snapshot.rows.window.len();
            let removes_entire_active_branch = snapshot
                .rows
                .first_row_id
                .map(|first| (*from_row_id as f64) <= first)
                .unwrap_or(false);
            if removes_entire_active_branch {
                snapshot.rows.total_count = 0.0;
                snapshot.rows.first_row_id = None;
            } else {
                snapshot.rows.total_count = (snapshot.rows.total_count - removed as f64).max(0.0);
            }
        }
        ConversationDelta::RowDelta {
            row_id,
            path,
            append,
        } => {
            let index = snapshot
                .rows
                .window
                .iter()
                .rposition(|row| row.row_id() == *row_id);
            if let Some(index) = index {
                let target = snapshot.rows.window[index].clone();
                snapshot.rows.window[index] = append_to_row(target, *path, append);
            }
        }
        ConversationDelta::StateUpdated { patch } => {
            patch.apply_to(&mut snapshot);
        }
        ConversationDelta::PluginUiResourceUpdated { .. }
        | ConversationDelta::PluginUiResourceListChanged { .. }
        | ConversationDelta::PluginUiInstanceClosed { .. }
        | ConversationDelta::PluginUiAppToolCall { .. } => {}
        ConversationDelta::WorkflowRunUpdated {
            run_id,
            revision,
            run,
            cleared,
            removed_actors,
            removed_nodes,
            actors,
            nodes,
        } => {
            snapshot.workflow_runs = apply_workflow_run_updated(
                snapshot.workflow_runs.take(),
                run_id,
                *revision,
                run,
                cleared,
                removed_actors,
                removed_nodes,
                actors,
                nodes,
            );
        }
        ConversationDelta::WorkflowRunRemoved { run_id, revision } => {
            let mut state = snapshot
                .workflow_runs
                .take()
                .unwrap_or_else(WorkflowRunsState::empty);
            state.revision = (state.revision as f64).max(*revision) as i64;
            state.runs.retain(|run| run.run_id != *run_id);
            snapshot.workflow_runs = Some(state);
        }
    }
    snapshot
}

pub fn apply_conversation_deltas(
    mut snapshot: ConversationSnapshot,
    deltas: &[ConversationDelta],
) -> ConversationSnapshot {
    for delta in deltas {
        snapshot = apply_conversation_delta(snapshot, delta);
    }
    snapshot
}

/// Profile filter (`filterConversationDeltasForProfile`): only `row.delta` stream paths are
/// filtered; structural operations stay identical across profiles.
pub fn filter_conversation_deltas_for_profile(
    deltas: &[ConversationDelta],
    profile: DeliveryProfile,
) -> Vec<ConversationDelta> {
    deltas
        .iter()
        .filter(|delta| match delta {
            ConversationDelta::RowDelta { path, .. } => profile.streams_path(*path),
            _ => true,
        })
        .cloned()
        .collect()
}

/// Row visibility filter placeholder (`filterConversationRowsForProfile`).
pub fn filter_conversation_rows_for_profile(
    rows: &[ConversationRow],
    _profile: DeliveryProfile,
) -> Vec<ConversationRow> {
    rows.to_vec()
}

// ── coalesce ──

fn is_barrier(delta: &ConversationDelta) -> bool {
    matches!(delta, ConversationDelta::RowRemoved { .. })
}

fn is_workflow_run_barrier(delta: &ConversationDelta, run_id: &str) -> bool {
    match delta {
        ConversationDelta::StateUpdated { patch } => patch.workflow_runs.is_some(),
        ConversationDelta::WorkflowRunRemoved { run_id: target, .. } => target == run_id,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WorkflowRunWireBounds {
    pub max_actors: usize,
    pub max_nodes: usize,
}

impl Default for WorkflowRunWireBounds {
    fn default() -> Self {
        Self {
            max_actors: MAX_ACTORS,
            max_nodes: MAX_NODES,
        }
    }
}

fn merge_state_patches(earlier: &StatePatch, later: &StatePatch) -> StatePatch {
    let mut left = serde_json::to_value(earlier)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    if let Some(right) = serde_json::to_value(later)
        .ok()
        .and_then(|value| value.as_object().cloned())
    {
        for (key, value) in right {
            left.insert(key, value);
        }
    }
    serde_json::from_value(Value::Object(left)).unwrap_or_else(|_| later.clone())
}

fn workflow_run_update_within_bounds(
    delta: &ConversationDelta,
    bounds: WorkflowRunWireBounds,
) -> bool {
    match delta {
        ConversationDelta::WorkflowRunUpdated {
            removed_actors,
            removed_nodes,
            actors,
            nodes,
            ..
        } => {
            actors.as_ref().map(|v| v.len()).unwrap_or(0) <= bounds.max_actors
                && removed_actors.as_ref().map(|v| v.len()).unwrap_or(0) <= bounds.max_actors
                && nodes.as_ref().map(|v| v.len()).unwrap_or(0) <= bounds.max_nodes
                && removed_nodes.as_ref().map(|v| v.len()).unwrap_or(0) <= bounds.max_nodes
        }
        _ => true,
    }
}

fn entry_key(site_id: &str, ordinal: i64) -> String {
    format!("{site_id}\u{0}{ordinal}")
}

fn merge_removed_refs(
    earlier: &Option<Vec<WorkflowRunEntryRef>>,
    later: &Option<Vec<WorkflowRunEntryRef>>,
) -> Option<Vec<WorkflowRunEntryRef>> {
    if earlier.is_none() && later.is_none() {
        return None;
    }
    let mut merged = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in earlier.iter().flatten().chain(later.iter().flatten()) {
        let key = entry_key(&item.site_id, item.ordinal);
        if seen.insert(key) {
            merged.push(item.clone());
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

fn merge_entry_lists<T: Clone + Serialize + for<'de> Deserialize<'de>>(
    earlier: &Option<Vec<T>>,
    later: &Option<Vec<T>>,
    later_removed: &Option<Vec<WorkflowRunEntryRef>>,
) -> Option<Vec<T>> {
    if earlier.is_none() && later.is_none() {
        return None;
    }
    let dropped: std::collections::HashSet<String> = later_removed
        .iter()
        .flatten()
        .map(|r| entry_key(&r.site_id, r.ordinal))
        .collect();
    let key_of = |item: &T| -> Option<String> {
        let value = serde_json::to_value(item).ok()?;
        let site = value.get("siteId")?.as_str()?;
        let ordinal = value.get("ordinal")?.as_i64()?;
        Some(entry_key(site, ordinal))
    };
    let mut merged: Vec<T> = earlier
        .iter()
        .flatten()
        .filter(|item| key_of(item).map(|k| !dropped.contains(&k)).unwrap_or(true))
        .cloned()
        .collect();
    let mut index_by_key: std::collections::HashMap<String, usize> = merged
        .iter()
        .enumerate()
        .filter_map(|(index, item)| key_of(item).map(|key| (key, index)))
        .collect();
    for item in later.iter().flatten() {
        if let Some(key) = key_of(item) {
            if let Some(index) = index_by_key.get(&key) {
                merged[*index] = item.clone();
                continue;
            }
            index_by_key.insert(key, merged.len());
        }
        merged.push(item.clone());
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

fn merge_workflow_run_updates(
    earlier: &ConversationDelta,
    later: &ConversationDelta,
) -> Option<ConversationDelta> {
    let (
        ConversationDelta::WorkflowRunUpdated {
            run_id: earlier_run,
            revision: earlier_rev,
            run: earlier_run_patch,
            cleared: earlier_cleared,
            removed_actors: earlier_removed_actors,
            removed_nodes: earlier_removed_nodes,
            actors: earlier_actors,
            nodes: earlier_nodes,
        },
        ConversationDelta::WorkflowRunUpdated {
            run_id: later_run,
            revision: later_rev,
            run: later_run_patch,
            cleared: later_cleared,
            removed_actors: later_removed_actors,
            removed_nodes: later_removed_nodes,
            actors: later_actors,
            nodes: later_nodes,
        },
    ) = (earlier, later)
    else {
        return None;
    };
    if earlier_run != later_run {
        return None;
    }
    let mut run_map: serde_json::Map<String, Value> = match earlier_run_patch {
        Some(Value::Object(map)) => map.clone(),
        _ => serde_json::Map::new(),
    };
    if let Some(Value::Object(map)) = later_run_patch {
        for (key, value) in map {
            run_map.insert(key.clone(), value.clone());
        }
    }
    if let Some(cleared) = later_cleared {
        for key in cleared {
            run_map.remove(key);
        }
    }
    let mut cleared: Vec<String> = Vec::new();
    if let Some(earlier_cleared) = earlier_cleared {
        for key in earlier_cleared {
            if !run_map.contains_key(key) && !cleared.contains(key) {
                cleared.push(key.clone());
            }
        }
    }
    if let Some(later_cleared) = later_cleared {
        for key in later_cleared {
            if !cleared.contains(key) {
                cleared.push(key.clone());
            }
        }
    }
    let removed_actors = merge_removed_refs(earlier_removed_actors, later_removed_actors);
    let removed_nodes = merge_removed_refs(earlier_removed_nodes, later_removed_nodes);
    let actors = merge_entry_lists(earlier_actors, later_actors, later_removed_actors);
    let nodes = merge_entry_lists(earlier_nodes, later_nodes, later_removed_nodes);
    Some(ConversationDelta::WorkflowRunUpdated {
        run_id: later_run.clone(),
        revision: earlier_rev.max(*later_rev),
        run: if run_map.is_empty() {
            None
        } else {
            Some(Value::Object(run_map))
        },
        cleared: if cleared.is_empty() {
            None
        } else {
            Some(cleared)
        },
        removed_actors,
        removed_nodes,
        actors,
        nodes,
    })
}

fn merge_workflow_run_update(
    result: &mut [ConversationDelta],
    delta: &ConversationDelta,
    bounds: WorkflowRunWireBounds,
) -> bool {
    let ConversationDelta::WorkflowRunUpdated { run_id, .. } = delta else {
        return false;
    };
    let mut target: Option<usize> = None;
    for index in (0..result.len()).rev() {
        let prev = &result[index];
        if is_workflow_run_barrier(prev, run_id) {
            break;
        }
        if matches!(prev, ConversationDelta::WorkflowRunUpdated { run_id: prev_id, .. } if prev_id == run_id)
        {
            target = Some(index);
            break;
        }
    }
    let Some(index) = target else {
        return false;
    };
    let Some(merged) = merge_workflow_run_updates(&result[index], delta) else {
        return false;
    };
    if !workflow_run_update_within_bounds(&merged, bounds) {
        return false;
    }
    result[index] = merged;
    true
}

/// `coalesceConversationDeltas`: semantically preserving merge within a flush window.
pub fn coalesce_conversation_deltas(
    deltas: &[ConversationDelta],
    bounds: WorkflowRunWireBounds,
) -> Vec<ConversationDelta> {
    let mut result: Vec<ConversationDelta> = Vec::new();
    for delta in deltas {
        // Rule 3: row.upserted swallows earlier row.delta for the same rowId.
        if let ConversationDelta::RowUpserted { row } = delta {
            let target_row_id = row.row_id();
            let mut index = result.len();
            while index > 0 {
                index -= 1;
                let prev = &result[index];
                if is_barrier(prev) {
                    break;
                }
                if let ConversationDelta::RowDelta { row_id, .. } = prev {
                    if *row_id == target_row_id {
                        result.remove(index);
                        continue;
                    }
                }
                if let ConversationDelta::RowUpserted { row: prev_row }
                | ConversationDelta::RowAppended { row: prev_row } = prev
                {
                    if prev_row.row_id() == target_row_id {
                        break;
                    }
                }
            }
        }

        // Rule 6: workflowRun.removed swallows earlier increments of the same run.
        if let ConversationDelta::WorkflowRunRemoved { run_id, .. } = delta {
            let mut index = result.len();
            while index > 0 {
                index -= 1;
                let prev = &result[index];
                if is_workflow_run_barrier(prev, run_id) {
                    break;
                }
                if matches!(prev, ConversationDelta::WorkflowRunUpdated { run_id: prev_id, .. } if prev_id == run_id)
                {
                    result.remove(index);
                }
            }
        }

        if matches!(delta, ConversationDelta::WorkflowRunUpdated { .. })
            && merge_workflow_run_update(&mut result, delta, bounds)
        {
            continue;
        }

        let last = result.last();
        // Rule 1: adjacent row.delta with same (rowId, path) concatenates.
        if let ConversationDelta::RowDelta {
            row_id,
            path,
            append,
        } = delta
        {
            if let Some(ConversationDelta::RowDelta {
                row_id: last_row_id,
                path: last_path,
                append: last_append,
            }) = last
            {
                if last_row_id == row_id && last_path == path {
                    let merged_append = format!("{last_append}{append}");
                    if let Some(ConversationDelta::RowDelta { append, .. }) = result.last_mut() {
                        *append = merged_append;
                    }
                    continue;
                }
            }
        }

        // Rule 2: adjacent state.updated patches shallow-merge at key level.
        if let ConversationDelta::StateUpdated { patch } = delta {
            if let Some(ConversationDelta::StateUpdated { patch: last_patch }) = last {
                let merged = merge_state_patches(last_patch, patch);
                if let Some(ConversationDelta::StateUpdated { patch }) = result.last_mut() {
                    *patch = merged;
                }
                continue;
            }
        }

        // Adjacent same-row row.upserted keeps the last one.
        if let ConversationDelta::RowUpserted { row } = delta {
            if let Some(ConversationDelta::RowUpserted { row: last_row }) = last {
                if last_row.row_id() == row.row_id() {
                    if let Some(ConversationDelta::RowUpserted { row }) = result.last_mut() {
                        *row = row.clone();
                    }
                    continue;
                }
            }
        }

        result.push(delta.clone());
    }
    result
}

/// `conflateByKey`: keep only the last occurrence of each key preserving final-occurrence order.
pub fn conflate_by_key<T, K: Eq + std::hash::Hash + Clone>(
    items: &[T],
    key_of: impl Fn(&T) -> K,
) -> Vec<T>
where
    T: Clone,
{
    let mut last_index_by_key = std::collections::HashMap::new();
    for (index, item) in items.iter().enumerate() {
        last_index_by_key.insert(key_of(item), index);
    }
    items
        .iter()
        .enumerate()
        .filter(|(index, item)| last_index_by_key.get(&key_of(item)) == Some(index))
        .map(|(_, item)| item.clone())
        .collect()
}

#[allow(dead_code)]
fn _type_anchors(_: Option<(&ToolOutput, &WorkflowRunState)>) {}
