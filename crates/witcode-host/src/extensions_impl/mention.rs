//! Tool-backed `composer.mention` backend routed to the session agent.
//!
//! `composer.mention` entries whose target is a tool must be resolved inside an
//! agent session (the MCP authorization chain is per-session). The native host
//! cannot execute session tools itself; it forwards the request to a connected
//! session peer through a [`HostChannelHub`] and reports:
//!
//! - `supported: true` + validated items when the session peer answers,
//! - `supported: false` when the peer does not support the plugin/tool,
//! - `session-unavailable` when no session peer is connected or the peer does
//!   not answer in time.

use std::sync::Arc;

use serde_json::{json, Value as Json};
use witcode_extensions::{
    ExtensionHostError, MentionToolBackend, MentionToolRequest, MentionToolResponse,
};

use super::channel::{HostChannelError, HostChannelHub};

/// Wire method used to resolve a tool-backed mention entry.
pub const MENTION_CALL_METHOD: &str = "mention.callTool";

/// Mention tool backend backed by a session-agent peer.
pub struct HostMentionToolBackend {
    hub: Arc<HostChannelHub>,
}

impl std::fmt::Debug for HostMentionToolBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostMentionToolBackend")
            .field("hub", &self.hub)
            .finish()
    }
}

impl HostMentionToolBackend {
    pub fn new(hub: Arc<HostChannelHub>) -> Self {
        Self { hub }
    }

    pub fn hub(&self) -> &Arc<HostChannelHub> {
        &self.hub
    }
}

fn map_session_error(error: HostChannelError) -> ExtensionHostError {
    let code = match error.code.as_str() {
        "unavailable" | "timeout" => "session-unavailable",
        other => other,
    };
    ExtensionHostError::with_code(code, error.message)
}

impl MentionToolBackend for HostMentionToolBackend {
    fn call_mention_tool(
        &self,
        request: &MentionToolRequest,
    ) -> Result<MentionToolResponse, ExtensionHostError> {
        let params = json!({
            "pluginId": request.plugin_id,
            "toolId": request.tool_id,
            "query": request.query,
            "sessionId": request.session_id,
            "workspace": {
                "workspacePath": request.workspace_path,
                "workspaceIdentity": request.workspace_identity,
            },
        });
        let raw = self
            .hub
            .request_sync(MENTION_CALL_METHOD, params)
            .map_err(map_session_error)?;
        let Some(object) = raw.as_object() else {
            return Err(ExtensionHostError::with_code(
                "protocol",
                "mention backend result must be an object",
            ));
        };
        let supported = match object.get("supported") {
            Some(Json::Bool(value)) => *value,
            _ => {
                return Err(ExtensionHostError::with_code(
                    "protocol",
                    "mention backend result must include a boolean `supported`",
                ))
            }
        };
        let items = match object.get("items") {
            None | Some(Json::Null) => Json::Array(Vec::new()),
            Some(value @ Json::Array(_)) => value.clone(),
            Some(_) => {
                return Err(ExtensionHostError::with_code(
                    "protocol",
                    "mention backend result `items` must be an array",
                ))
            }
        };
        Ok(MentionToolResponse { supported, items })
    }
}
