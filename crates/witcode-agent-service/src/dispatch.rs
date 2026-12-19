//! `witcode-rpc` channel adapter for the native `witcode-agent` service.
//!
//! `call` receives one positional params object and returns a JSON value
//! (`undefined` for `void`). All 144 contract methods are dispatched to a
//! functional module; unknown methods fail with `Method not found: <command>`
//! and unknown events fail with `Event not found: <event>`.

use std::sync::Arc;

use serde_json::Value as Json;
use witcode_rpc::{
    BoxFuture, CancellationToken, Error, EventListener, ServerChannel, Subscription, Value,
};

use crate::service::WitCodeAgentService;
use crate::wire::{args_from_value, method_not_found, params_from_args};

/// Channel handler dispatching the 144 `witcode-agent` RPC methods.
pub struct WitCodeAgentChannel {
    service: Arc<WitCodeAgentService>,
}

impl WitCodeAgentChannel {
    pub fn new(service: Arc<WitCodeAgentService>) -> Self {
        Self { service }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for WitCodeAgentChannel {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        _cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        Box::pin(async move {
            let args = args_from_value(&arg);
            let params = params_from_args(&args);
            self.service.clone().dispatch(command, params).await
        })
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.service.listen_event(event, arg, listener)
    }
}

const SESSION_METHODS: [&str; 22] = [
    "initialize",
    "disposeAll",
    "disposeWorkspace",
    "createSession",
    "resumeSession",
    "listSessions",
    "readSession",
    "readSessionMessages",
    "readSessionEvents",
    "closeSession",
    "ensureSessionReady",
    "getSessionLifecycle",
    "sendPrompt",
    "setModel",
    "setMode",
    "setThoughtLevel",
    "stopSessionRuntime",
    "restartSessionRuntime",
    "compactSession",
    "respondProviderRuntimeHeaders",
    "respondSessionRuntimePreferences",
    "getWorkspaceRuntimeIdentity",
];

const SESSION_METHODS_REST: [&str; 2] = ["readWorkspacePresentation", "goalSession"];

const V4_METHODS: [&str; 36] = [
    "initializeConversationV4",
    "helloConversationV4",
    "setConnectionFlowStateV4",
    "subscribeConversationV4",
    "unsubscribeConversationV4",
    "resyncConversationV4",
    "sendConversationCommandV4",
    "queryConversationCommandsV4",
    "queryCommandResult",
    "conversationRowsRangeV4",
    "conversationPlansV4",
    "conversationInputPredictionV4",
    "conversationFileChangesV4",
    "conversationFileRewindPreviewV4",
    "backgroundBashOutputV4",
    "controlOffPeakExecutionV4",
    "reconcileSessionsIndexV4",
    "subscribeSessionsIndexV4",
    "unsubscribeSessionsIndexV4",
    "resyncSessionsIndexV4",
    "subscribeWorkspaceConfigV4",
    "unsubscribeWorkspaceConfigV4",
    "resyncWorkspaceConfigV4",
    "conversationWorkflowRunsV4",
    "conversationWorkflowRunEventsV4",
    "conversationWorkflowRunArtifactsV4",
    "conversationWorkflowRunArtifactDataV4",
    "conversationWorkflowRunArtifactReadV4",
    "conversationWorkflowRunWorkspaceV4",
    "conversationWorkflowRunNodeResultV4",
    "getContextComposition",
    "getTaskTokenUsage",
    "readSessionDebug",
    "listSessionSubagents",
    "getAppUsageStats",
    "testModelConnectivity",
];

const MISC_METHODS: [&str; 15] = [
    "generateWorkspaceText",
    "supportsWorktreeCwd",
    "supportsExtensionInputSource",
    "supportsConversationQuoteComment",
    "hasActiveCuaOperationTurn",
    "collectLocalRuntimeChildProcesses",
    "syncAppRuntimePreferences",
    "syncDynamicWorkflowUserMode",
    "getStorageStartupState",
    "prepareStorage",
    "previewSessionDeletion",
    "previewSessionDeletions",
    "executeSessionDeletion",
    "purgeSessionData",
    "measureSessionData",
];

const STORAGE_METHODS: [&str; 8] = [
    "getStorageStartupState",
    "prepareStorage",
    "previewSessionDeletion",
    "previewSessionDeletions",
    "executeSessionDeletion",
    "purgeSessionData",
    "measureSessionData",
    "releaseSessionsUnderDirectory",
];

const ATTACHMENT_METHODS: [&str; 8] = [
    "attachmentBeginV4",
    "attachmentChunkV4",
    "attachmentCommitV4",
    "attachmentAbortV4",
    "attachmentReadV4",
    "attachmentPreviewSourceV4",
    "conversationAttachmentReadV4",
    "conversationAttachmentStatV4",
];

const AUTOMATION_METHODS: [&str; 10] = [
    "createAutomation",
    "listAutomations",
    "listAllAutomations",
    "updateAutomation",
    "deleteAutomation",
    "setAutomationEnabled",
    "runAutomationNow",
    "restartAutomation",
    "listAutomationRuns",
    "deleteAutomationRun",
];

const WORKFLOW_METHODS: [&str; 8] = [
    "listSavedWorkflows",
    "getSavedWorkflow",
    "deleteSavedWorkflow",
    "moveSavedWorkflow",
    "updateSavedWorkflowMeta",
    "listSavedWorkflowRuns",
    "saveSavedWorkflowFromRun",
    "findSavedWorkflowForRun",
];

const PLUGIN_METHODS: [&str; 40] = [
    "addPluginMarketplace",
    "removePluginMarketplace",
    "updatePluginMarketplace",
    "installPlugin",
    "cancelPluginOperation",
    "uninstallPlugin",
    "updatePlugin",
    "restoreBuiltinPlugin",
    "configurePlugin",
    "resetPluginConfig",
    "validatePlugin",
    "describePlugin",
    "setPluginEnabled",
    "setWorkspacePluginTrust",
    "listPlugins",
    "getPluginsOverview",
    "getPluginReferenceCatalog",
    "resolveSuggestedPluginReference",
    "getPluginMentionItems",
    "listPluginUiSurfaces",
    "validateMcpUiInstance",
    "closeMcpUiInstance",
    "recycleMcpUiInstance",
    "openMcpUiInstance",
    "callMcpToolForUi",
    "cancelMcpToolCallForUi",
    "readMcpResourceForUi",
    "listMcpResourcesForUi",
    "listMcpResourceTemplatesForUi",
    "subscribeMcpResourceForUi",
    "unsubscribeMcpResourceForUi",
    "registerAppToolsForUi",
    "unregisterAppToolsForUi",
    "claimAppToolCallForUi",
    "resolveAppToolCallForUi",
    "sampleMcpApp",
    "cancelMcpAppSampling",
    "readMcpResource",
    "listMcpServerStatuses",
    "setWorkspaceMcpTrust",
];

const PLUGIN_METHODS_REST: [&str; 2] = ["grantWorkspaceHookTrust", "getSkillReferenceCatalog"];

impl WitCodeAgentService {
    pub(crate) async fn dispatch(
        self: Arc<Self>,
        command: &str,
        params: Json,
    ) -> Result<Value, Error> {
        self.ensure_off_peak_scheduler_started();
        if SESSION_METHODS.contains(&command) || SESSION_METHODS_REST.contains(&command) {
            return crate::session_methods::handle(self, command, params).await;
        }
        if V4_METHODS.contains(&command) {
            return crate::v4_methods::handle(self, command, params).await;
        }
        if ATTACHMENT_METHODS.contains(&command) {
            return crate::attachment_methods::handle(self, command, params).await;
        }
        if AUTOMATION_METHODS.contains(&command) {
            return crate::automation_methods::handle(self, command, params).await;
        }
        if WORKFLOW_METHODS.contains(&command) {
            return crate::workflow_methods::handle(self, command, params).await;
        }
        if PLUGIN_METHODS.contains(&command) || PLUGIN_METHODS_REST.contains(&command) {
            return crate::plugin_methods::handle(self, command, params).await;
        }
        if STORAGE_METHODS.contains(&command) {
            return crate::misc_methods::handle_storage(self, command, params).await;
        }
        if MISC_METHODS.contains(&command) {
            return crate::misc_methods::handle_misc(self, command, params).await;
        }
        Err(method_not_found(command))
    }
}
