//! Host [`ChannelReplyPort`] backed by `BotsService::reply_to_channel` (G12).
//!
//! Authorization comes exclusively from the per-turn trusted bot-group input
//! intent (`HostSessionStorePort::read_topic_input_intent`, G6): the model
//! cannot select the task, bot, chat, or authorization id. Without an admitted
//! bot-group intent the port fails closed with `PermissionDenied` and never
//! calls the bots service.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use witcode_oauth::BotsService;
use witcode_tools::{ChannelReplyPort, CoreError, CoreErrorType, SessionStorePort, ToolContext};

pub const NO_ADMITTED_CHANNEL_AUTHORIZATION_MESSAGE: &str =
    "No admitted channel authorization is available for this input";

pub struct HostChannelReplyPort {
    bots: Arc<BotsService>,
    workspace_path: String,
    workspace_identity: Option<String>,
    session_store: Arc<dyn SessionStorePort>,
}

impl HostChannelReplyPort {
    pub fn new(
        bots: Arc<BotsService>,
        workspace_path: impl Into<String>,
        workspace_identity: Option<String>,
        session_store: Arc<dyn SessionStorePort>,
    ) -> Self {
        Self {
            bots,
            workspace_path: workspace_path.into().trim().to_string(),
            workspace_identity: workspace_identity
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            session_store,
        }
    }

    fn no_authorization() -> CoreError {
        CoreError::new(
            CoreErrorType::PermissionDenied,
            NO_ADMITTED_CHANNEL_AUTHORIZATION_MESSAGE,
        )
        .recoverable(true)
    }
}

impl std::fmt::Debug for HostChannelReplyPort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostChannelReplyPort")
            .field("workspace_path", &self.workspace_path)
            .field("workspace_identity", &self.workspace_identity)
            .finish()
    }
}

#[async_trait]
impl ChannelReplyPort for HostChannelReplyPort {
    async fn reply(&self, parts: &Value, context: &ToolContext) -> Result<Value, CoreError> {
        if !parts.is_array() {
            return Err(CoreError::new(
                CoreErrorType::InvalidInput,
                "Channel reply parts must be an array",
            ));
        }
        let intent = self
            .session_store
            .read_topic_input_intent(&context.session_id, None)?
            .ok_or_else(Self::no_authorization)?;
        let source_command_id = intent.source_command_id.trim();
        if source_command_id.is_empty() {
            return Err(Self::no_authorization());
        }
        let Some(source) = intent.bot_group_source else {
            return Err(Self::no_authorization());
        };
        let Some(authorization_id) = source
            .authorization_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Err(Self::no_authorization());
        };
        let mut request = json!({
            "taskId": context.session_id,
            "inputId": source_command_id,
            "toolCallId": context.tool_call_id,
            "workspacePath": self.workspace_path,
            "authorizationId": authorization_id,
            "parts": parts,
        });
        if let Some(identity) = &self.workspace_identity {
            request["workspaceIdentity"] = Value::String(identity.clone());
        }
        self.bots
            .reply_to_channel(&request)
            .await
            .map_err(|error| CoreError::new(CoreErrorType::ToolExecutionFailed, error.message))
    }
}
