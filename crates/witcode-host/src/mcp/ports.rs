//! Host service ports for the `WaitForMcpServers` and `ToolSearch` tools.
//!
//! Both ports resolve the calling workspace's [`HostMcpRuntime`] at call time,
//! so they always observe the live server catalog (including servers started
//! after the tool registry was built).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use witcode_mcp_runtime::{
    FailureKind, McpRuntimeServerStatus, McpServerStatusKind, McpToolDescriptor,
};
use witcode_tools::{CoreError, McpServerWaitPort, ToolContext, ToolSearchPort};

use super::HostMcpRuntime;

/// Poll interval for `WaitForMcpServers`.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// `McpServerWaitPort` backed by a workspace MCP runtime.
pub struct HostMcpServerWaitPort {
    mcp: Arc<HostMcpRuntime>,
    workspace_path: PathBuf,
    workspace_identity: Option<String>,
}

impl HostMcpServerWaitPort {
    pub fn new(
        mcp: Arc<HostMcpRuntime>,
        workspace_path: impl Into<PathBuf>,
        workspace_identity: Option<String>,
    ) -> Self {
        Self {
            mcp,
            workspace_path: workspace_path.into(),
            workspace_identity,
        }
    }
}

#[derive(Default)]
struct WaitReport {
    connected: Vec<String>,
    failed: Vec<String>,
    still_pending: Vec<String>,
    needs_auth: Vec<String>,
    disabled: Vec<String>,
    unknown: Vec<String>,
}

impl WaitReport {
    fn ready(&self) -> bool {
        self.failed.is_empty()
            && self.still_pending.is_empty()
            && self.needs_auth.is_empty()
            && self.disabled.is_empty()
            && self.unknown.is_empty()
    }

    fn to_json(&self) -> Value {
        json!({
            "ready": self.ready(),
            "connected": self.connected,
            "failed": self.failed,
            "stillPending": self.still_pending,
            "needsAuth": self.needs_auth,
            "disabled": self.disabled,
            "unknown": self.unknown,
            "isError": !self.ready(),
        })
    }
}

fn failure_needs_auth(kind: Option<FailureKind>) -> bool {
    matches!(
        kind,
        Some(
            FailureKind::OauthAuthorizationFailed
                | FailureKind::NotAuthenticated
                | FailureKind::CodingPlanRequired
        )
    )
}

fn classify(status: &McpRuntimeServerStatus, report: &mut WaitReport) {
    match status.status {
        McpServerStatusKind::Connected => report.connected.push(status.name.clone()),
        McpServerStatusKind::Connecting | McpServerStatusKind::Disconnected => {
            report.still_pending.push(status.name.clone())
        }
        McpServerStatusKind::Failed => {
            if failure_needs_auth(status.failure_kind) {
                report.needs_auth.push(status.name.clone());
            } else {
                report.failed.push(status.name.clone());
            }
        }
        McpServerStatusKind::Disabled | McpServerStatusKind::Untrusted => {
            report.disabled.push(status.name.clone())
        }
    }
}

fn classify_all(runtime: &witcode_mcp_runtime::McpRuntime, requested: &[String]) -> WaitReport {
    let statuses = runtime.server_statuses();
    let mut report = WaitReport::default();
    for name in requested {
        match statuses.get(name) {
            Some(status) => classify(status, &mut report),
            None => report.unknown.push(name.clone()),
        }
    }
    report
}

#[async_trait]
impl McpServerWaitPort for HostMcpServerWaitPort {
    async fn wait(
        &self,
        servers: Option<&[String]>,
        timeout_ms: u64,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        let handle = self
            .mcp
            .ensure_workspace_with_identity(
                &self.workspace_path,
                self.workspace_identity.as_deref(),
            )
            .await
            .map_err(|error| {
                CoreError::configuration(format!("MCP runtime unavailable: {error}"))
            })?;
        let requested: Vec<String> = match servers {
            Some(names) => names
                .iter()
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect(),
            None => handle.runtime.server_names(),
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let report = classify_all(&handle.runtime, &requested);
            if report.still_pending.is_empty() || Instant::now() >= deadline {
                return Ok(report.to_json());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::time::sleep(WAIT_POLL_INTERVAL.min(remaining)).await;
        }
    }
}

/// `ToolSearchPort` backed by the live workspace MCP tool catalog plus the
/// server status snapshot (pending / failed servers).
pub struct HostToolSearchPort {
    mcp: Arc<HostMcpRuntime>,
    workspace_path: PathBuf,
    workspace_identity: Option<String>,
}

impl HostToolSearchPort {
    pub fn new(
        mcp: Arc<HostMcpRuntime>,
        workspace_path: impl Into<PathBuf>,
        workspace_identity: Option<String>,
    ) -> Self {
        Self {
            mcp,
            workspace_path: workspace_path.into(),
            workspace_identity,
        }
    }
}

#[async_trait]
impl ToolSearchPort for HostToolSearchPort {
    async fn search(
        &self,
        query: &str,
        max_results: u32,
        _context: &ToolContext,
    ) -> Result<Value, CoreError> {
        let handle = self
            .mcp
            .ensure_workspace_with_identity(
                &self.workspace_path,
                self.workspace_identity.as_deref(),
            )
            .await
            .map_err(|error| {
                CoreError::configuration(format!("MCP runtime unavailable: {error}"))
            })?;
        let tools = handle.runtime.list_model_tools();
        let total_deferred_tools = tools.iter().filter(|tool| !tool.always_load).count();
        let matches = match_tools(&tools, query, max_results as usize);
        // Full definitions for the matched tools so the model can invoke a
        // deferred tool immediately after discovery (tool-search `local`/
        // `auto` modes hide the contract itself).
        let matched_definitions = tool_definitions_for(&tools, &matches);

        let statuses = handle.runtime.server_statuses();
        let pending_mcp_servers: Vec<String> = statuses
            .values()
            .filter(|status| status.status == McpServerStatusKind::Connecting)
            .map(|status| status.name.clone())
            .collect();
        let failed_mcp_servers: Vec<Value> = statuses
            .values()
            .filter(|status| status.status == McpServerStatusKind::Failed)
            .map(|status| {
                json!({
                    "name": status.name,
                    "error": status
                        .error
                        .clone()
                        .unwrap_or_else(|| "failed to connect".to_string()),
                })
            })
            .collect();

        let mut payload = json!({
            "matches": matches,
            "tools": matched_definitions,
            "total_deferred_tools": total_deferred_tools,
            "pending_mcp_servers": pending_mcp_servers,
        });
        if !failed_mcp_servers.is_empty() {
            payload["failed_mcp_servers"] = Value::Array(failed_mcp_servers);
        }
        Ok(payload)
    }
}

const SELECT_PREFIX: &str = "select:";

/// 安全剥离 `select:` 前缀（ASCII 大小写不敏感）。
///
/// 不能按字节直接切片：查询可能以多字节 UTF-8 字符开头，`query[..7]` 会因非字符边界
/// panic。`str::get` 在边界不合法时返回 `None`，此时按普通关键词查询处理。
fn strip_select_prefix(query: &str) -> Option<&str> {
    let prefix = query.get(..SELECT_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(SELECT_PREFIX) {
        return None;
    }
    query.get(SELECT_PREFIX.len()..)
}

/// Full model-facing definitions (`name`/`description`/`inputSchema`) for the
/// matched tool names, in match order.
fn tool_definitions_for(tools: &[McpToolDescriptor], matches: &[String]) -> Vec<Value> {
    matches
        .iter()
        .filter_map(|name| {
            let tool = tools.iter().find(|tool| tool.name == *name)?;
            Some(json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input_schema,
            }))
        })
        .collect()
}

fn match_tools(tools: &[McpToolDescriptor], query: &str, max_results: usize) -> Vec<String> {
    let query = query.trim();
    if query.is_empty() || max_results == 0 {
        return Vec::new();
    }
    if let Some(selection) = strip_select_prefix(query) {
        let mut matches = Vec::new();
        for name in selection.split(',') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if let Some(tool) = tools
                .iter()
                .find(|tool| tool.name.eq_ignore_ascii_case(name))
            {
                if !matches.contains(&tool.name) {
                    matches.push(tool.name.clone());
                }
            }
            if matches.len() >= max_results {
                break;
            }
        }
        return matches;
    }

    let keywords: Vec<String> = query
        .split_whitespace()
        .map(|keyword| keyword.to_ascii_lowercase())
        .filter(|keyword| !keyword.is_empty())
        .collect();
    if keywords.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(u32, &str)> = Vec::new();
    for tool in tools {
        let name = tool.name.to_ascii_lowercase();
        let haystack = format!(
            "{} {} {}",
            tool.name,
            tool.description.as_deref().unwrap_or_default(),
            tool.search_hint.as_deref().unwrap_or_default()
        )
        .to_ascii_lowercase();
        let mut score = 0u32;
        let mut matched = true;
        for keyword in &keywords {
            if !haystack.contains(keyword) {
                matched = false;
                break;
            }
            if name.contains(keyword) {
                score += 2;
            } else {
                score += 1;
            }
        }
        if matched {
            if name == query.to_ascii_lowercase() {
                score += 10;
            }
            scored.push((score, tool.name.as_str()));
        }
    }
    scored.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(right.1)));
    scored
        .into_iter()
        .take(max_results)
        .map(|(_, name)| name.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(name: &str, description: &str) -> McpToolDescriptor {
        McpToolDescriptor {
            server_name: "mock".to_string(),
            tool_name: name.to_string(),
            name: name.to_string(),
            description: Some(description.to_string()),
            input_schema: json!({"type": "object"}),
            output_schema: None,
            annotations: None,
            timeout_ms: None,
            always_load: false,
            search_hint: None,
            visibility: Vec::new(),
            ui: None,
            raw_meta: None,
        }
    }

    #[test]
    fn select_matches_exact_names_and_keywords_match_metadata() {
        let tools = vec![
            descriptor("mcp__mock__echo", "Echo text back"),
            descriptor("mcp__mock__add", "Add two numbers"),
            descriptor("TaskStop", "Kill a background task"),
        ];
        assert_eq!(
            match_tools(&tools, "select:mcp__mock__echo,missing", 5),
            vec!["mcp__mock__echo"]
        );
        assert_eq!(match_tools(&tools, "echo", 5), vec!["mcp__mock__echo"]);
        assert_eq!(match_tools(&tools, "kill task", 5), vec!["TaskStop"]);
        assert!(match_tools(&tools, "no-such-tool", 5).is_empty());
        assert!(match_tools(&tools, "echo", 0).is_empty());
    }

    #[test]
    fn matched_tools_carry_name_description_and_input_schema() {
        let mut echo = descriptor("mcp__mock__echo", "Echo text back");
        echo.input_schema = json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        });
        let tools = vec![echo, descriptor("mcp__mock__add", "Add two numbers")];
        let definitions = tool_definitions_for(&tools, &["mcp__mock__add".to_string()]);
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0]["name"], "mcp__mock__add");
        assert_eq!(definitions[0]["description"], "Add two numbers");
        assert_eq!(definitions[0]["inputSchema"], json!({"type": "object"}));

        let definitions = tool_definitions_for(
            &tools,
            &["mcp__mock__echo".to_string(), "missing".to_string()],
        );
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0]["inputSchema"]["required"][0], json!("text"));
    }

    #[test]
    fn select_prefix_handles_non_ascii_queries_without_panicking() {
        let tools = vec![
            descriptor("mcp__mock__echo", "Echo text back"),
            descriptor("mcp__mock__add", "Add two numbers"),
        ];
        // 多字节首字符：旧实现会按字节切片 panic。
        assert!(match_tools(&tools, "选择工具", 5).is_empty());
        assert!(match_tools(&tools, "中文", 5).is_empty());
        // 前缀后紧跟多字节参数：前缀识别正确且不 panic。
        assert_eq!(
            match_tools(&tools, "select:mcp__mock__echo,中文工具", 5),
            vec!["mcp__mock__echo"]
        );
        // 大小写不敏感，且 select: 后为空时返回空结果。
        assert_eq!(
            match_tools(&tools, "SELECT:mcp__mock__add", 5),
            vec!["mcp__mock__add"]
        );
        assert!(match_tools(&tools, "select:", 5).is_empty());
        // 不足 7 字节、恰好边界为多字节时按关键词处理，不 panic。
        assert!(match_tools(&tools, "selec", 5).is_empty());
        assert!(match_tools(&tools, "select：mcp__mock__echo", 5).is_empty());
    }
}
