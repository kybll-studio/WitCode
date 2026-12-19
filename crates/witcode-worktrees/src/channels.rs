//! `witcode-rpc` channel handlers for `managed-worktrees` and
//! `managed-worktree-inventory`.
//!
//! Dispatch follows the upstream `ProxyChannel.fromService` convention: the
//! wire `arg` is a positional argument array, results are JSON values
//! (`Value::Undefined` for `void`), unknown methods return
//! `Method not found: <command>` and unknown events return
//! `Event not found: <event>`.

use std::sync::Arc;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels;

use crate::inventory::{
    ManagedWorktreeInventoryService, MeasureWorktreeParams, PruneWorktreesParams,
    RemoveWorktreeParams,
};
use crate::service::{
    CreationIdParams, ForkToWorktreeParams, IsWorktreeAvailableParams, ListStartRefsParams,
    ManagedWorktreeServices, ManagedWorktreesService, RetryCreationParams, StartNewTaskParams,
    SupportsWorktreeCwdParams,
};
use crate::wire::{args_from_value, event_not_found, method_not_found, required_params, to_wire};

pub const MANAGED_WORKTREES_METHODS: [&str; 9] = [
    "startNewTask",
    "forkToWorktree",
    "retryCreation",
    "continueWithoutWorktree",
    "dismissCreation",
    "listCreations",
    "listStartRefs",
    "isWorktreeAvailable",
    "supportsWorktreeCwd",
];

pub const MANAGED_WORKTREES_EVENTS: [&str; 2] = ["onDidChangeCreations", "onDidSettleCreation"];

pub const MANAGED_WORKTREE_INVENTORY_METHODS: [&str; 4] = [
    "listWorktrees",
    "measureWorktree",
    "removeWorktree",
    "pruneWorktrees",
];

pub const MANAGED_WORKTREE_INVENTORY_EVENTS: [&str; 1] = ["onDidChangeWorktrees"];

// ── managed-worktrees ─────────────────────────────────────────────────────────

pub struct ManagedWorktreesChannel {
    service: Arc<ManagedWorktreesService>,
}

impl ManagedWorktreesChannel {
    pub fn new(service: impl Into<Arc<ManagedWorktreesService>>) -> Self {
        Self {
            service: service.into(),
        }
    }

    pub fn channel_name() -> &'static str {
        service_channels::MANAGED_WORKTREES
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "startNewTask" => {
                let params: StartNewTaskParams = required_params(&args, 0, "params")?;
                let result = self.service.start_new_task(params).await?;
                to_wire(&result)
            }
            "forkToWorktree" => {
                let params: ForkToWorktreeParams = required_params(&args, 0, "params")?;
                let result = self.service.fork_to_worktree(params).await?;
                to_wire(&result)
            }
            "retryCreation" => {
                let params: RetryCreationParams = required_params(&args, 0, "params")?;
                self.service.retry_creation(params).await?;
                Ok(Value::Undefined)
            }
            "continueWithoutWorktree" => {
                let params: CreationIdParams = required_params(&args, 0, "params")?;
                self.service.continue_without_worktree(params).await?;
                Ok(Value::Undefined)
            }
            "dismissCreation" => {
                let params: CreationIdParams = required_params(&args, 0, "params")?;
                self.service.dismiss_creation(params).await?;
                Ok(Value::Undefined)
            }
            "listCreations" => {
                let creations = self.service.list_creations().await?;
                to_wire(&creations)
            }
            "listStartRefs" => {
                let params: ListStartRefsParams = required_params(&args, 0, "params")?;
                match self.service.list_start_refs(params).await? {
                    Some(refs) => to_wire(&refs),
                    None => Ok(Value::Null),
                }
            }
            "isWorktreeAvailable" => {
                let params: IsWorktreeAvailableParams = required_params(&args, 0, "params")?;
                let available = self.service.is_worktree_available(params).await?;
                Ok(Value::Bool(available))
            }
            "supportsWorktreeCwd" => {
                let params: SupportsWorktreeCwdParams = required_params(&args, 0, "params")?;
                let supported = self.service.supports_worktree_cwd(params).await?;
                Ok(Value::Bool(supported))
            }
            other => Err(method_not_found(other)),
        }
    }

    /// Subscribes to one event; `onDidChangeCreations` immediately replays the
    /// current creation snapshot to the new listener.
    pub fn listen_event(
        &self,
        event: &str,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            "onDidChangeCreations" => Ok(self.service.subscribe_creations(listener)),
            "onDidSettleCreation" => Ok(self.service.subscribe_settlement(listener)),
            other => Err(event_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ManagedWorktreesChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.listen_event(event, listener)
    }
}

// ── managed-worktree-inventory ────────────────────────────────────────────────

pub struct ManagedWorktreeInventoryChannel {
    service: Arc<ManagedWorktreeInventoryService>,
}

impl ManagedWorktreeInventoryChannel {
    pub fn new(service: impl Into<Arc<ManagedWorktreeInventoryService>>) -> Self {
        Self {
            service: service.into(),
        }
    }

    pub fn channel_name() -> &'static str {
        service_channels::MANAGED_WORKTREE_INVENTORY
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "listWorktrees" => {
                let entries = self.service.list_worktrees().await?;
                to_wire(&entries)
            }
            "measureWorktree" => {
                let params: MeasureWorktreeParams = required_params(&args, 0, "params")?;
                match self.service.measure_worktree(params).await? {
                    Some(usage) => to_wire(&usage),
                    None => Ok(Value::Null),
                }
            }
            "removeWorktree" => {
                let params: RemoveWorktreeParams = required_params(&args, 0, "params")?;
                let result = self.service.remove_worktree(params).await?;
                to_wire(&result)
            }
            "pruneWorktrees" => {
                let params: PruneWorktreesParams = required_params(&args, 0, "params")?;
                self.service.prune_worktrees(params).await?;
                Ok(Value::Undefined)
            }
            other => Err(method_not_found(other)),
        }
    }

    /// Subscribes to `onDidChangeWorktrees`; the new listener immediately
    /// receives an initial (void) snapshot.
    pub fn listen_event(
        &self,
        event: &str,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        match event {
            "onDidChangeWorktrees" => Ok(self.service.subscribe_changes(listener)),
            other => Err(event_not_found(other)),
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ManagedWorktreeInventoryChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move { self.dispatch(command, &arg).await })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        _arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.listen_event(event, listener)
    }
}

// ── Registration ──────────────────────────────────────────────────────────────

/// Registers the `managed-worktrees` channel handler.
pub fn register_managed_worktrees_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<ManagedWorktreesService>>,
) {
    server.register_channel(
        ManagedWorktreesChannel::channel_name(),
        Arc::new(ManagedWorktreesChannel::new(service)),
    );
}

/// Registers the `managed-worktree-inventory` channel handler.
pub fn register_managed_worktree_inventory_channel<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    service: impl Into<Arc<ManagedWorktreeInventoryService>>,
) {
    server.register_channel(
        ManagedWorktreeInventoryChannel::channel_name(),
        Arc::new(ManagedWorktreeInventoryChannel::new(service)),
    );
}

/// Registers both managed worktree channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    services: &ManagedWorktreeServices,
) {
    register_managed_worktrees_channel(server, Arc::clone(&services.worktrees));
    register_managed_worktree_inventory_channel(server, Arc::clone(&services.inventory));
}

/// Channel names implemented by this crate.
pub fn implemented_channel_names() -> [&'static str; 2] {
    [
        service_channels::MANAGED_WORKTREES,
        service_channels::MANAGED_WORKTREE_INVENTORY,
    ]
}
