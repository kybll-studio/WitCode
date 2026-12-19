//! Model-visible MCP tool naming, ported from WitCode v4.2.0
//! `apps/witcode-cli/packages/core/src/mcp/name.ts` and `adapters/src/mcp/descriptor.ts`.
//!
//! Note: upstream v4.2.0 uses `mcp__<server>__<tool>` (double underscores), not
//! `mcp:<server>:<tool>`; this crate aligns to the upstream wire/contract format.

use regex::Regex;
use std::sync::LazyLock;

pub const MCP_TOOL_NAME_PREFIX: &str = "mcp__";

static INVALID_NAME_CHARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_-]").expect("valid regex"));
static REPEATED_UNDERSCORES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"_+").expect("valid regex"));
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid regex"));

pub fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with(MCP_TOOL_NAME_PREFIX)
}

/// Upstream `sanitizeMcpName`: replace non `[A-Za-z0-9_-]` with `_`, collapse `_+`, fallback
/// to `unknown` when empty.
pub fn sanitize_mcp_name_part(name: &str) -> String {
    let sanitized = INVALID_NAME_CHARS.replace_all(name, "_");
    let collapsed = REPEATED_UNDERSCORES.replace_all(&sanitized, "_");
    if collapsed.is_empty() {
        "unknown".to_string()
    } else {
        collapsed.into_owned()
    }
}

pub fn to_mcp_tool_name(server_name: &str, tool_name: &str) -> String {
    format!(
        "{MCP_TOOL_NAME_PREFIX}{}__{}",
        sanitize_mcp_name_part(server_name),
        sanitize_mcp_name_part(tool_name)
    )
}

/// Upstream `matchesModelVisibleMcpServerName` (case-insensitive containment).
pub fn matches_model_visible_mcp_server_name(required_name: &str, server_name: &str) -> bool {
    let expected = required_name.trim().to_lowercase();
    if expected.is_empty() {
        return false;
    }
    let raw = server_name.trim().to_lowercase();
    let visible = sanitize_mcp_name_part(server_name).to_lowercase();
    raw == expected || visible == expected || raw.contains(&expected) || visible.contains(&expected)
}

/// Upstream `normalizeMcpStdioCommand`: on Windows unwrap `cmd /c <command> ...` so a
/// shell-wrapped command is not double-wrapped.
pub fn normalize_stdio_command(
    command: &str,
    args: &[String],
    is_windows: bool,
) -> (String, Vec<String>) {
    let lower = command.to_ascii_lowercase();
    if is_windows && (lower == "cmd" || lower == "cmd.exe") && args.len() >= 2 && args[0] == "/c" {
        let unwrapped = args[1].clone();
        if !unwrapped.is_empty() {
            return (unwrapped, args[2..].to_vec());
        }
    }
    (command.to_string(), args.to_vec())
}

pub fn normalize_search_hint(value: &str) -> String {
    WHITESPACE.replace_all(value, " ").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_follow_upstream_format() {
        assert_eq!(
            to_mcp_tool_name("filesystem", "read file"),
            "mcp__filesystem__read_file"
        );
        assert_eq!(
            to_mcp_tool_name("plugin:video-kit:server", "tts/generate"),
            "mcp__plugin_video-kit_server__tts_generate"
        );
        assert_eq!(to_mcp_tool_name("", ""), "mcp__unknown__unknown");
        assert!(is_mcp_tool_name("mcp__s__t"));
        assert!(!is_mcp_tool_name("read_file"));
    }

    #[test]
    fn server_name_matching_is_case_insensitive_containment() {
        assert!(matches_model_visible_mcp_server_name("File", "filesystem"));
        assert!(matches_model_visible_mcp_server_name(
            "my_server",
            "my server"
        ));
        assert!(!matches_model_visible_mcp_server_name("  ", "server"));
    }

    #[test]
    fn windows_cmd_wrapper_is_unwrapped() {
        let args = vec![
            "/c".to_string(),
            "npx".to_string(),
            "-y".to_string(),
            "pkg".to_string(),
        ];
        let (command, rest) = normalize_stdio_command("cmd.exe", &args, true);
        assert_eq!(command, "npx");
        assert_eq!(rest, vec!["-y".to_string(), "pkg".to_string()]);
        let (command, rest) = normalize_stdio_command("cmd", &args, false);
        assert_eq!(command, "cmd");
        assert_eq!(rest, args);
    }
}
