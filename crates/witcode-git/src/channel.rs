//! `ServerChannel` adapters for the `git` and `git-checkpoint` ServiceChannels.
//!
//! Mirrors upstream `ProxyChannel`: `arg` is the positional argument array
//! produced by the client proxy, the first element is the params object, and
//! responses are serialized with camelCase fields exactly like `git.ts`.
//! Neither channel declares events in the v4.2.0 contract, so every `listen`
//! call returns `Event not found: <event>`.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;
use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels;

use crate::checkpoint::GitCheckpointService;
use crate::error::{event_not_found, invalid_params, method_not_found};
use crate::service::GitService;
use crate::types::*;

// ── Value <-> serde_json conversions ────────────────────────────────────────

fn value_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Undefined | Value::Null => serde_json::Value::Null,
        Value::Bool(flag) => serde_json::Value::Bool(*flag),
        Value::Int(integer) => serde_json::Value::Number((*integer).into()),
        Value::Float(number) => {
            if number.is_finite() {
                serde_json::Number::from_f64(*number)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        Value::String(text) => serde_json::Value::String(text.clone()),
        Value::Buffer(bytes) | Value::VSBuffer(bytes) => serde_json::Value::Array(
            bytes
                .iter()
                .map(|byte| serde_json::Value::Number((*byte as i64).into()))
                .collect(),
        ),
        Value::Array(items) => serde_json::Value::Array(items.iter().map(value_to_json).collect()),
        Value::Object(entries) => {
            let mut map = serde_json::Map::with_capacity(entries.len());
            for (key, entry) in entries {
                if matches!(entry, Value::Undefined) {
                    continue;
                }
                map.insert(key.clone(), value_to_json(entry));
            }
            serde_json::Value::Object(map)
        }
    }
}

fn json_to_value<T: Serialize>(value: &T) -> Result<Value, Error> {
    let json = serde_json::to_value(value)
        .map_err(|error| Error::named("Error", format!("Failed to serialize result: {error}")))?;
    Ok(Value::from(json))
}

// ── Argument parsing ────────────────────────────────────────────────────────

fn call_args(arg: &Value) -> Result<&[Value], Error> {
    match arg {
        Value::Array(items) => Ok(items.as_slice()),
        Value::Undefined | Value::Null => Ok(&[]),
        _ => Err(Error::named(
            "Error",
            "Invalid RPC arguments: expected an array of method arguments",
        )),
    }
}

fn parse_params<T: DeserializeOwned>(arg: &Value, method: &str) -> Result<T, Error> {
    let args = call_args(arg)?;
    let first = args
        .first()
        .ok_or_else(|| invalid_params(method, "missing argument object"))?;
    let Some(_) = first.as_object() else {
        return Err(invalid_params(method, "expected an object argument"));
    };
    let json = value_to_json(first);
    serde_json::from_value::<T>(json).map_err(|error| invalid_params(method, error.to_string()))
}

// ── git channel ─────────────────────────────────────────────────────────────

pub struct GitChannel {
    service: Arc<GitService>,
}

impl GitChannel {
    pub fn new(service: Arc<GitService>) -> Self {
        Self { service }
    }

    pub fn service(&self) -> &Arc<GitService> {
        &self.service
    }

    async fn dispatch(&self, command: &str, arg: Value) -> Result<Value, Error> {
        match command {
            "commit" => {
                let request: GitCommitRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.commit(&request).await?)
            }
            "createBranchAndSwitch" => {
                let request: GitCreateBranchRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.create_branch_and_switch(&request).await?)
            }
            "discardPaths" => {
                let request: GitDiscardPathsRequest = parse_params(&arg, command)?;
                self.service.discard_paths(&request).await?;
                Ok(Value::Undefined)
            }
            "generateCommitMessage" => {
                let request: GitGenerateCommitMessageRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.generate_commit_message(&request).await?)
            }
            "getBranchComparison" => {
                let request: GitRepositoryRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.get_branch_comparison(&request).await?)
            }
            "getChanges" => {
                let request: GitChangesRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.get_changes(&request).await?)
            }
            "getCommitGraph" => {
                let request: GitCommitGraphRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.get_commit_graph(&request).await?)
            }
            "getDiff" => {
                let request: GitDiffQuery = parse_params(&arg, command)?;
                json_to_value(&self.service.get_diff(&request).await?)
            }
            "getIdentity" => {
                let request: GitRepositoryRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.get_identity(&request).await?)
            }
            "getIgnoredPaths" => {
                let request: GitIgnoredPathsRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.get_ignored_paths(&request).await?)
            }
            "getLocalBranches" => {
                let request: GitRepositoryRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.get_local_branches(&request).await?)
            }
            "getRepositorySummary" => {
                let request: GitRepositoryRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.get_repository_summary(&request).await?)
            }
            "getWorkspaceRepositoryInfo" => {
                let request: GitRepositoryRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.get_workspace_repository_info(&request).await?)
            }
            "push" => {
                let request: GitPushRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.push(&request).await?)
            }
            "refresh" => {
                let request: GitRefreshRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.refresh(&request).await?)
            }
            "stagePaths" => {
                let request: GitPathMutationRequest = parse_params(&arg, command)?;
                self.service.stage_paths(&request).await?;
                Ok(Value::Undefined)
            }
            "switchBranch" => {
                let request: GitSwitchBranchRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.switch_branch(&request).await?)
            }
            "unstagePaths" => {
                let request: GitPathMutationRequest = parse_params(&arg, command)?;
                self.service.unstage_paths(&request).await?;
                Ok(Value::Undefined)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for GitChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move { self.dispatch(&command, arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

/// Registers the `git` channel on a [`witcode_rpc::ChannelServer`].
pub fn register_git_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<GitService>,
) {
    server.register_channel(service_channels::GIT, Arc::new(GitChannel::new(service)));
}

// ── git-checkpoint channel ──────────────────────────────────────────────────

pub struct GitCheckpointChannel {
    service: Arc<GitCheckpointService>,
}

impl GitCheckpointChannel {
    pub fn new(service: Arc<GitCheckpointService>) -> Self {
        Self { service }
    }

    pub fn service(&self) -> &Arc<GitCheckpointService> {
        &self.service
    }

    async fn dispatch(&self, command: &str, arg: Value) -> Result<Value, Error> {
        match command {
            "createCheckpoint" => {
                let request: GitRepositoryRequest = parse_params(&arg, command)?;
                json_to_value(&self.service.create_checkpoint(&request).await?)
            }
            "deleteCheckpoint" => {
                let request: GitCheckpointRequest = parse_params(&arg, command)?;
                self.service.delete_checkpoint(&request).await?;
                Ok(Value::Undefined)
            }
            "diffCheckpoints" => {
                let request: GitCheckpointDiffQuery = parse_params(&arg, command)?;
                json_to_value(&self.service.diff_checkpoints(&request).await?)
            }
            "restoreBetweenCheckpoints" => {
                let request: GitCheckpointRestoreQuery = parse_params(&arg, command)?;
                json_to_value(&self.service.restore_between_checkpoints(&request).await?)
            }
            other => Err(method_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for GitCheckpointChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        let command = command.to_owned();
        Box::pin(async move { self.dispatch(&command, arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        _listener: EventListener,
    ) -> Result<Subscription, Error> {
        Err(event_not_found(event))
    }
}

/// Registers the `git-checkpoint` channel on a [`witcode_rpc::ChannelServer`].
pub fn register_git_checkpoint_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: Arc<GitCheckpointService>,
) {
    server.register_channel(
        service_channels::GIT_CHECKPOINT,
        Arc::new(GitCheckpointChannel::new(service)),
    );
}

/// Registers both git channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    git: Arc<GitService>,
    git_checkpoint: Arc<GitCheckpointService>,
) {
    register_git_channel(server, git);
    register_git_checkpoint_channel(server, git_checkpoint);
}
