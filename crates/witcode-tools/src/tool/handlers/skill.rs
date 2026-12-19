//! Skill: loads local skill instructions from project and user skill roots
//! (project `.witcode/skills`; home `.witcode/skills`; plus `.agents/skills`,
//! `.claude/skills` in both scopes).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{ToolError, ToolHandlerFailure};
use crate::tool::context::ToolContext;
use crate::tool::edit_matchers::levenshtein_distance;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::support::{handler_failure, with_timeout, PermBuilder};

pub const SKILL_TOOL_NAME: &str = "Skill";
pub const MAX_SKILL_BYTES: usize = 100_000;
pub const WORKFLOW_SKILL_MAX_BYTES: usize = 200_000;
const DYNAMIC_WORKFLOW_SKILL_NAME: &str = "dynamic-workflows";
const SKILL_SUGGESTION_MAX_DISTANCE: usize = 2;
const MAX_SKILL_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SCAN_DEPTH: usize = 4;

#[derive(Debug, Clone)]
struct Frontmatter {
    name: Option<String>,
    body: String,
}

fn parse_frontmatter(raw: &str) -> Frontmatter {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed_start = normalized.strip_prefix('\u{feff}').unwrap_or(&normalized);
    if !trimmed_start.starts_with("---\n") {
        return Frontmatter {
            name: None,
            body: normalized,
        };
    }
    let rest = &trimmed_start[4..];
    let Some(end_index) = rest.find("\n---") else {
        return Frontmatter {
            name: None,
            body: normalized,
        };
    };
    let header = &rest[..end_index];
    let after = &rest[end_index + 4..];
    let body = after.strip_prefix('\n').unwrap_or(after).to_string();
    let mut name = None;
    for line in header.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        if key == "name" && !value.is_empty() {
            name = Some(value);
        }
    }
    Frontmatter { name, body }
}

#[derive(Debug, Clone)]
struct DiscoveredSkill {
    name: String,
    path: PathBuf,
    base_directory: PathBuf,
}

fn skill_roots(context: &ToolContext) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |path: PathBuf| {
        let normalized = crate::paths::normalize_lexical(&path);
        if !roots.iter().any(|existing: &PathBuf| {
            existing.to_string_lossy().to_ascii_lowercase()
                == normalized.to_string_lossy().to_ascii_lowercase()
        }) {
            roots.push(normalized);
        }
    };
    for base in [&context.working_directory, &context.workspace_root] {
        for relative in [".witcode/skills", ".agents/skills", ".claude/skills"] {
            push(base.join(relative));
        }
    }
    if let Some(home) = context.resolved_home_directory() {
        for relative in [".witcode/skills", ".agents/skills", ".claude/skills"] {
            push(home.join(relative));
        }
    }
    roots
}

fn read_skill_file(
    file_path: &Path,
    base_directory: &Path,
    fallback_name: &str,
) -> Option<DiscoveredSkill> {
    let metadata = fs::metadata(file_path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SKILL_FILE_BYTES {
        return None;
    }
    let raw = fs::read_to_string(file_path).ok()?;
    let frontmatter = parse_frontmatter(&raw);
    let name = frontmatter
        .name
        .filter(|name| !name.trim().is_empty() && !contains_path_separator(name))
        .unwrap_or_else(|| fallback_name.to_string());
    if name.trim().is_empty() || contains_path_separator(&name) {
        return None;
    }
    Some(DiscoveredSkill {
        name,
        path: file_path.to_path_buf(),
        base_directory: base_directory.to_path_buf(),
    })
}

fn contains_path_separator(value: &str) -> bool {
    value.contains('/') || value.contains('\\') || value.contains("..") || value.contains('\0')
}

fn scan_directory(directory: &Path, depth: usize, collected: &mut Vec<DiscoveredSkill>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    for path in paths {
        let Some(file_name) = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
        else {
            continue;
        };
        if matches!(file_name.as_str(), "node_modules" | "target" | ".git") {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            let mut found = false;
            for candidate in ["SKILL.md", "skill.md"] {
                let skill_file = path.join(candidate);
                if skill_file.is_file() {
                    if let Some(skill) = read_skill_file(&skill_file, &path, &file_name) {
                        collected.push(skill);
                    }
                    found = true;
                    break;
                }
            }
            if !found {
                scan_directory(&path, depth + 1, collected);
            }
        } else if metadata.is_file() && file_name.to_ascii_lowercase().ends_with(".md") {
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().to_string())
                .unwrap_or_default();
            if let Some(skill) = read_skill_file(&path, directory, &stem) {
                collected.push(skill);
            }
        }
    }
}

fn discover_skills(context: &ToolContext) -> Vec<DiscoveredSkill> {
    let mut all = Vec::new();
    let mut seen = HashMap::new();
    for root in skill_roots(context) {
        let mut discovered = Vec::new();
        scan_directory(&root, 0, &mut discovered);
        for skill in discovered {
            let key = skill.name.to_ascii_lowercase();
            if seen.contains_key(&key) {
                continue;
            }
            seen.insert(key, all.len());
            all.push(skill);
        }
    }
    all
}

fn find_skill<'a>(skills: &'a [DiscoveredSkill], requested: &str) -> Option<&'a DiscoveredSkill> {
    skills
        .iter()
        .find(|skill| skill.name == requested)
        .or_else(|| {
            skills
                .iter()
                .find(|skill| skill.name.eq_ignore_ascii_case(requested))
        })
}

fn suggest_skill_name(skills: &[DiscoveredSkill], requested: &str) -> Option<String> {
    let requested_chars: Vec<char> = requested.chars().collect();
    let mut suggestion: Option<String> = None;
    let mut best_distance = SKILL_SUGGESTION_MAX_DISTANCE + 1;
    for skill in skills {
        if skill.name == requested {
            continue;
        }
        let candidate_chars: Vec<char> = skill.name.chars().collect();
        if candidate_chars.len().abs_diff(requested_chars.len()) > SKILL_SUGGESTION_MAX_DISTANCE {
            continue;
        }
        let distance = levenshtein_distance(&requested_chars, &candidate_chars);
        if distance <= SKILL_SUGGESTION_MAX_DISTANCE && distance < best_distance {
            best_distance = distance;
            suggestion = Some(skill.name.clone());
        }
    }
    suggestion
}

fn truncate_utf8(content: &str, max_bytes: usize) -> (String, bool) {
    if content.len() <= max_bytes {
        return (content.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    (content[..end].to_string(), true)
}

fn expand_variables(content: &str, base_directory: &str, args: Option<&str>) -> String {
    let expanded = content
        .replace("${CLAUDE_SKILL_DIR}", base_directory)
        .replace("${WITCODE_SKILL_DIR}", base_directory);
    match args {
        Some(args) => expanded
            .replace("${ARGUMENTS}", args)
            .replace("$ARGUMENTS", args),
        None => expanded,
    }
}

struct SkillInput {
    skill: String,
    args: Option<String>,
}

fn parse_skill_input(input: &Value) -> Result<SkillInput, ToolHandlerFailure> {
    let Some(object) = input.as_object() else {
        return Err(ToolHandlerFailure::new(1, "Skill input must be an object"));
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "skill" | "name" | "args") {
            return Err(ToolHandlerFailure::new(
                1,
                format!("Unknown Skill input field: {key}"),
            ));
        }
    }
    let skill_value = object
        .get("skill")
        .or_else(|| object.get("name"))
        .ok_or_else(|| ToolHandlerFailure::new(1, "Skill input requires a `skill` field"))?;
    let Some(skill) = skill_value.as_str() else {
        return Err(ToolHandlerFailure::new(1, "`skill` must be a string"));
    };
    if skill.trim().is_empty() {
        return Err(ToolHandlerFailure::new(
            1,
            format!("Invalid skill format: {skill}"),
        ));
    }
    let args = match object.get("args") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(ToolHandlerFailure::new(1, "`args` must be a string")),
    };
    Ok(SkillInput {
        skill: skill.to_string(),
        args,
    })
}

fn validate_skill_input(input: &Value) -> Result<(), ToolHandlerFailure> {
    parse_skill_input(input).map(|_| ())
}

pub struct SkillHandler;

#[async_trait]
impl ToolHandler for SkillHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let parsed = parse_skill_input(&input).map_err(ToolError::HandlerFailure)?;
        if parsed.skill.trim().is_empty() || contains_path_separator(&parsed.skill) {
            return Err(handler_failure(
                2,
                format!("Unknown skill: {}", parsed.skill),
            ));
        }
        let skills = discover_skills(context);
        let Some(skill) = find_skill(&skills, &parsed.skill) else {
            let message = match suggest_skill_name(&skills, &parsed.skill) {
                Some(suggestion) => {
                    format!(
                        "Unknown skill: {}. Did you mean {suggestion}?",
                        parsed.skill
                    )
                }
                None => format!("Unknown skill: {}", parsed.skill),
            };
            return Err(handler_failure(2, message));
        };
        let raw = fs::read_to_string(&skill.path).map_err(|error| {
            handler_failure(2, format!("Failed to read skill {}: {error}", parsed.skill))
        })?;
        let frontmatter = parse_frontmatter(&raw);
        let max_bytes = if skill.name == DYNAMIC_WORKFLOW_SKILL_NAME {
            WORKFLOW_SKILL_MAX_BYTES
        } else {
            MAX_SKILL_BYTES
        };
        let (truncated_content, truncated) = truncate_utf8(frontmatter.body.trim(), max_bytes);
        let base_directory = skill.base_directory.to_string_lossy().to_string();
        let expanded =
            expand_variables(&truncated_content, &base_directory, parsed.args.as_deref());
        let mut lines = Vec::new();
        lines.push(format!("<skill_content name=\"{}\">", skill.name));
        lines.push(format!("# Skill: {}", skill.name));
        lines.push(String::new());
        lines.push(expanded);
        lines.push(String::new());
        lines.push(format!("Base directory for this skill: {base_directory}"));
        lines.push("Relative paths in this skill are relative to this base directory.".to_string());
        if truncated {
            lines.push("[Skill content truncated]".to_string());
        }
        lines.push("</skill_content>".to_string());
        Ok(Value::String(lines.join("\n")))
    }
}

pub fn format_skill_model_content(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        other => other
            .get("content")
            .and_then(Value::as_str)
            .map(|content| content.to_string())
            .unwrap_or_else(|| serde_json::to_string(other).unwrap_or_default()),
    }
}

pub fn create_skill_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        SKILL_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::Session,
        RiskLevel::Low,
        false,
    )
    .description("Invoke a skill.\n\nA skill is a packaged set of instructions the user or project has set up for a particular kind of task (deploy steps, a review checklist, a repo-specific workflow). Available skills appear in a system-reminder listing with one-line descriptions. When the task at hand is one a listed skill covers, call this tool first — the skill's instructions load into the turn for you to follow in place of your default approach. Users may also ask for one by name (`/<name>`, or \"slash command\"); that's a request to invoke it.\n\n- `skill`: exact name from the listing, no leading slash. Plugin skills use `plugin:skill`.\n- `args`: optional arguments to pass through.\n\nOnly names from the listing (or that the user typed explicitly) are valid. Built-in CLI commands (`/help`, `/clear`, …) aren't skills. If a `<command-name>` block is already present this turn, the skill is loaded — follow it directly rather than calling again.\n")
    .timeout_ms(30_000)
    .max_output_bytes(210_000);
    let permission = PermBuilder::new(
        "skill",
        "Skill loads local instructions into session context",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::Session)
    .needs_approval(false)
    .patterns(&[ToolPermissionPatternSource::ToolName])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let schema = json!({
        "type": "object",
        "properties": {
            "skill": {"type": "string", "description": "The name of a skill from the available-skills list. Do not guess names."},
            "args": {"type": "string", "description": "Optional arguments for the skill"},
            "name": {"type": "string", "minLength": 1, "description": "Legacy alias for `skill`"}
        },
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Load local skill instructions into the current session context",
            permission,
            Arc::new(SkillHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_skill_input(input)));
    spec.format_model_content = Some(Arc::new(format_skill_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(root: &Path, name: &str, body: &str) {
        let dir = root.join(".witcode/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test skill\n---\n{body}"),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn skill_loads_local_markdown_and_expands_base_directory() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_skill(
            dir.path(),
            "review",
            "Follow ${CLAUDE_SKILL_DIR} rules.\nArgs: $ARGUMENTS",
        );
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-skill")
            .with_home_directory(home.path());
        let output = SkillHandler
            .handle(json!({"skill": "review", "args": "strict"}), &ctx)
            .await
            .unwrap();
        let text = output.as_str().unwrap();
        assert!(text.contains("<skill_content name=\"review\">"));
        assert!(text.contains("# Skill: review"));
        assert!(text.contains("Follow "));
        assert!(text.contains("rules."));
        assert!(text.contains("Args: strict"));
        assert!(text.contains("Base directory for this skill:"));
        assert!(text.contains("Relative paths in this skill are relative to this base directory."));
        assert_eq!(format_skill_model_content(&output), text);
        // Legacy `name` input also works.
        let legacy = SkillHandler
            .handle(json!({"name": "review"}), &ctx)
            .await
            .unwrap();
        assert!(legacy.as_str().unwrap().contains("# Skill: review"));
    }

    #[tokio::test]
    async fn skill_unknown_suggests_close_name_and_validates_blank() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "review", "body");
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-skill")
            .with_home_directory(home.path());
        let error = SkillHandler
            .handle(json!({"skill": "revew"}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, 2);
                assert_eq!(
                    failure.message,
                    "Unknown skill: revew. Did you mean review?"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        let error = SkillHandler
            .handle(json!({"skill": "  "}), &ctx)
            .await
            .unwrap_err();
        match error {
            ToolError::HandlerFailure(failure) => {
                assert_eq!(failure.error_code, 1);
                assert_eq!(failure.message, "Invalid skill format:   ");
            }
            other => panic!("unexpected {other:?}"),
        }
        let error = SkillHandler
            .handle(json!({"skill": "../etc"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::HandlerFailure(_)));
    }

    #[tokio::test]
    async fn skill_truncates_oversized_content() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let big = "a".repeat(MAX_SKILL_BYTES + 50);
        write_skill(dir.path(), "big", &big);
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-skill")
            .with_home_directory(home.path());
        let output = SkillHandler
            .handle(json!({"skill": "big"}), &ctx)
            .await
            .unwrap();
        let text = output.as_str().unwrap();
        assert!(text.contains("[Skill content truncated]"));
        assert!(text.len() < MAX_SKILL_BYTES + 2_000);
    }

    #[test]
    fn skill_spec_matches_contract_metadata() {
        let spec = create_skill_tool_spec();
        assert_eq!(spec.metadata.name, "Skill");
        assert!(spec.metadata.read_only);
        assert_eq!(spec.metadata.side_effect_scope, SideEffectScope::Session);
        assert_eq!(spec.permission.as_ref().unwrap().permission, "skill");
    }
}
