pub mod background;
pub mod cancel;
pub mod context;
pub mod diff;
pub mod edit_matchers;
pub mod executor;
pub mod handlers;
pub mod ports;
pub mod read_state;
pub mod registry;
pub mod schema;
pub mod spec;
pub mod types;

pub use background::{
    BackgroundCommandSpec, BackgroundTaskManager, BackgroundTaskSnapshot, StopTaskError,
};
pub use cancel::{CancelToken, LinkedCancel};
pub use context::{
    validate_topic_input_source, EnterPlanModeTransition, ExitPlanModeTransition,
    InMemorySessionState, RuntimeScope, SessionModePort, SessionStorePort, ToolContext,
    ToolValidationContext, TopicContextMessage, TopicInputBotGroupSource, TopicInputIntent,
    TopicResourceMessageCount,
};
pub use diff::{count_patch_lines, create_structured_patch, DiffHunk};
pub use executor::{
    DefaultHookRunner, HookRunner, ToolCall, ToolExecutionError, ToolExecutionResult, ToolExecutor,
    ToolExecutorOptions,
};
pub use ports::{
    AskUserQuestionPort, AutomationPort, BrowserCloseResult, BrowserNavigationResult,
    BrowserNavigationStatus, BrowserPageState, BrowserRect, BrowserScreenshotClip,
    BrowserScreenshotResult, BrowserSnapshotElement, BrowserSnapshotResult, BrowserTabSummary,
    BrowserTabsAction, BrowserTabsResult, BrowserToolAction, BrowserToolError, BrowserToolPort,
    BrowserToolRequest, BrowserToolResponse, BrowserToolRoute, ChannelReplyPort,
    CoordinatorResponse, CoordinatorResponsePort, EscalateOutcome, McpServerWaitPort, ModelCatalog,
    ModelCatalogPort, ModelEntry, NodeReplPort, NodeReplRequest, OffPeakPort, PluginDiscoveryPort,
    ResolveQuestionOutcome, SubagentLaunchRequest, SubagentPort, SubmitOutcome, SubmitViolation,
    ToolPorts, ToolSearchPort, TopicResourceOutput, TopicResourcePort, TopicResourceRequest,
    WebSearchBackend, WebSearchRequest, WorkflowEscalatePort, WorkflowRuntimePort,
    WorkflowSubmitPort,
};
pub use registry::{ToolRegistry, ToolRegistryContract};
pub use spec::{ToolEntry, ToolHandler, ToolSpec, ToolTimeoutPolicy};
pub use types::{ToolApprovalGate, ToolOutcome};
