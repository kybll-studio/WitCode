//! Contract self-check data for the `witcode-task` ServiceChannel.
//!
//! The authoritative list lives in `contracts/witcode-4.2/service-channels.json`
//! (channel `witcode-task`, 66 methods + 6 events). Tests and startup
//! diagnostics can compare the implementation arrays against that contract
//! with [`validate_contract`].

/// Methods exposed by the `witcode-task` channel, in contract order.
pub const WITCODE_TASK_METHODS: [&str; 66] = [
    "archiveTask",
    "branchTaskFromPrompt",
    "cancelBotGroupInput",
    "cancelTaskCommand",
    "checkCodexConnectivity",
    "compactSession",
    "createTask",
    "deleteArchivedTask",
    "deleteArchivedTasks",
    "deleteTask",
    "deliverSessionMessage",
    "enqueueTaskCommand",
    "getBotGroupTaskBlockReason",
    "getModelTrajectory",
    "getTaskConfigOptions",
    "getTaskMeta",
    "getTaskModelSelection",
    "getTaskNativeSessionLogFile",
    "getTaskSessionFilePath",
    "getTaskSnapshot",
    "getTaskSnapshotBody",
    "getTaskSnapshotRef",
    "getTaskSnapshotToolCallsSlice",
    "getTaskSnapshotWithEtag",
    "getTaskTokenUsage",
    "getWorkspaceProviderConfigFile",
    "goalSession",
    "importClaudeSessions",
    "initialize",
    "invalidateBotTopicInputs",
    "listActiveTaskIds",
    "listArchivedTasks",
    "listDeletedTaskIds",
    "listPermanentlyDeletedTaskIds",
    "listPinnedTaskIds",
    "listPinnedTasks",
    "listTaskList",
    "listTasks",
    "permanentlyDeleteArchivedTask",
    "previewArchivedTaskDeletion",
    "previewArchivedTaskDeletions",
    "promoteTaskCommand",
    "readBotTopicExecution",
    "readBotTopicSummaries",
    "releaseWorkspacePreparation",
    "renameTask",
    "respondElicitation",
    "respondPermission",
    "restartWorkspaceProcess",
    "resumeTask",
    "scanImportableClaudeSessions",
    "sendPrompt",
    "sendSessionMessageDeliveryResult",
    "setAssistantMessageFeedback",
    "setAutomationSessionConfig",
    "setConfigOption",
    "setMode",
    "setModel",
    "setTaskPinned",
    "setTaskUnread",
    "stopBotTopicExecution",
    "stopGeneration",
    "submitBotGroupInput",
    "switchAgent",
    "syncTaskSessionBinding",
    "unarchiveTask",
];

/// Events exposed by the `witcode-task` channel, in contract order.
pub const WITCODE_TASK_EVENTS: [&str; 6] = [
    "onDynamicStreamEvent",
    "onDynamicTaskEvent",
    "onDynamicTaskReady",
    "onDynamicTaskTerminalOutcome",
    "onDynamicWorkspaceEvent",
    "onError",
];

/// Compares a contract method/event list against the implemented arrays.
///
/// Both sides are sorted before comparison so the order in the contract JSON
/// does not cause false failures, while missing/extra members are reported
/// with full diagnostics.
pub fn validate_contract(
    contract_methods: &[String],
    contract_events: &[String],
) -> Result<(), String> {
    let mut expected_methods: Vec<String> = contract_methods
        .iter()
        .map(|value| value.trim().to_string())
        .collect();
    expected_methods.sort();
    let mut actual_methods: Vec<String> = WITCODE_TASK_METHODS
        .iter()
        .map(|value| value.to_string())
        .collect();
    actual_methods.sort();
    if expected_methods != actual_methods {
        let missing: Vec<&String> = expected_methods
            .iter()
            .filter(|item| !actual_methods.contains(item))
            .collect();
        let extra: Vec<&String> = actual_methods
            .iter()
            .filter(|item| !expected_methods.contains(item))
            .collect();
        return Err(format!(
            "witcode-task method mismatch: missing={missing:?} extra={extra:?}"
        ));
    }
    let mut expected_events: Vec<String> = contract_events
        .iter()
        .map(|value| value.trim().to_string())
        .collect();
    expected_events.sort();
    let mut actual_events: Vec<String> = WITCODE_TASK_EVENTS
        .iter()
        .map(|value| value.to_string())
        .collect();
    actual_events.sort();
    if expected_events != actual_events {
        let missing: Vec<&String> = expected_events
            .iter()
            .filter(|item| !actual_events.contains(item))
            .collect();
        let extra: Vec<&String> = actual_events
            .iter()
            .filter(|item| !expected_events.contains(item))
            .collect();
        return Err(format!(
            "witcode-task event mismatch: missing={missing:?} extra={extra:?}"
        ));
    }
    Ok(())
}
