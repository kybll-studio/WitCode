//! Plugin manifest parsing and component enumeration shared by plugin listing, detail
//! description and validation.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value as Json};

use crate::util::{
    is_absolute_user_path, normalize_lexical, parse_markdown_frontmatter, resolve_inside,
};

pub const PLUGIN_MANIFEST_PATHS: [&str; 4] = [
    ".witcode-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".codex-plugin/plugin.json",
    // Legacy ZCode cache/plugin manifests remain readable as a compatibility fallback.
    ".zcode-plugin/plugin.json",
];

/// Parsed plugin manifest with the fields consumed by plugin services.
#[derive(Debug, Clone)]
pub struct ParsedPluginManifest {
    pub raw: Json,
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub author: Option<String>,
    pub author_url: Option<String>,
    pub homepage: Option<String>,
}

fn non_empty_string(value: Option<&Json>) -> Option<String> {
    match value {
        Some(Json::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// Validates and extracts the core fields of a plugin manifest (`plugin.json`).
pub fn parse_plugin_manifest(raw: &Json) -> Result<ParsedPluginManifest, String> {
    let Some(object) = raw.as_object() else {
        return Err("Plugin manifest must be a JSON object".to_owned());
    };
    let name = match object.get("name") {
        Some(Json::String(value)) if !value.trim().is_empty() => value.trim().to_owned(),
        Some(_) => return Err("Plugin manifest field 'name' must be a non-empty string".to_owned()),
        None => return Err("Plugin manifest is missing required field 'name'".to_owned()),
    };
    let version = match object.get("version") {
        None | Some(Json::Null) => None,
        Some(Json::String(value)) => Some(value.clone()),
        Some(_) => return Err("Plugin manifest field 'version' must be a string".to_owned()),
    };
    let description = match object.get("description") {
        None | Some(Json::Null) => None,
        Some(Json::String(value)) => Some(value.clone()),
        Some(_) => return Err("Plugin manifest field 'description' must be a string".to_owned()),
    };
    let homepage = match object.get("homepage") {
        None | Some(Json::Null) => None,
        Some(Json::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        Some(Json::String(_)) => None,
        Some(_) => return Err("Plugin manifest field 'homepage' must be a string".to_owned()),
    };
    let (author, author_url) = match object.get("author") {
        None | Some(Json::Null) => (None, None),
        Some(Json::String(value)) if !value.trim().is_empty() => (Some(value.clone()), None),
        Some(Json::String(_)) => (None, None),
        Some(Json::Object(author_obj)) => {
            let author_name = non_empty_string(author_obj.get("name"));
            let author_link = non_empty_string(author_obj.get("url"));
            (author_name, author_link)
        }
        Some(_) => {
            return Err("Plugin manifest field 'author' must be a string or object".to_owned())
        }
    };
    Ok(ParsedPluginManifest {
        raw: raw.clone(),
        name,
        version,
        description,
        author,
        author_url,
        homepage,
    })
}

/// Locates the plugin manifest file using the upstream priority order.
pub fn find_plugin_manifest_path(root: &Path) -> Option<PathBuf> {
    for relative in PLUGIN_MANIFEST_PATHS {
        let candidate = root.join(relative);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Reads and parses the plugin manifest under `root`.
pub fn read_plugin_manifest(root: &Path) -> Result<(PathBuf, ParsedPluginManifest), String> {
    let manifest_path = find_plugin_manifest_path(root)
        .ok_or_else(|| format!("Plugin manifest not found: {}", root.display()))?;
    let text = fs::read_to_string(&manifest_path).map_err(|error| {
        format!(
            "Failed to read plugin manifest {}: {error}",
            manifest_path.display()
        )
    })?;
    let raw: Json = serde_json::from_str(&text).map_err(|error| {
        format!(
            "Invalid plugin manifest {}: {error}",
            manifest_path.display()
        )
    })?;
    let parsed = parse_plugin_manifest(&raw)?;
    Ok((manifest_path, parsed))
}

/// Reads a manifest referenced text file from disk if present.
pub fn read_text_if_exists(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

fn parse_path_list(value: Option<&Json>) -> Vec<String> {
    match value {
        Some(Json::String(text)) if !text.trim().is_empty() => vec![text.clone()],
        Some(Json::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .filter(|text| !text.trim().is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn is_inside(root: &Path, path: &Path) -> bool {
    let normalized_root = normalize_lexical(root);
    let normalized = normalize_lexical(path);
    normalized.starts_with(&normalized_root)
}

/// Resolves component roots (declared paths or the default directory) inside `root`.
/// Escaping paths are reported through `diagnostics` and skipped.
pub fn resolve_component_roots(
    root: &Path,
    manifest: &Json,
    key: &str,
    diagnostics: &mut Vec<Json>,
) -> Vec<PathBuf> {
    let explicit = parse_path_list(manifest.get(key));
    let mut paths: Vec<String> = Vec::new();
    let default_dir = root.join(key);
    if (key != "skills" || manifest.get("skills").is_none()) && default_dir.is_dir() {
        paths.push(key.to_owned());
    }
    paths.extend(explicit);
    let mut roots = Vec::new();
    for raw in paths {
        let resolved = if is_absolute_user_path(&raw) {
            let candidate = normalize_lexical(Path::new(&raw));
            if is_inside(root, &candidate) {
                Some(candidate)
            } else {
                None
            }
        } else {
            resolve_inside(root, &raw)
        };
        let Some(path) = resolved else {
            diagnostics.push(json!({
                "code": "plugin_component_path_invalid",
                "message": format!("Plugin {key} path escapes plugin root: {raw}"),
                "severity": "error",
            }));
            continue;
        };
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    roots
}

fn scan_markdown_dir(dir: &Path, out: &mut Vec<Json>) {
    if !dir.is_dir() {
        return;
    }
    let mut entries: Vec<_> = match fs::read_dir(dir) {
        Ok(iter) => iter.filter_map(Result::ok).collect(),
        Err(_) => return,
    };
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            scan_markdown_dir(&path, out);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        if stem.eq_ignore_ascii_case("readme") || stem.eq_ignore_ascii_case("skill") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap_or_default();
        let (fm_name, fm_description) = parse_markdown_frontmatter(&text);
        let name = fm_name.unwrap_or(stem);
        if name.is_empty() {
            continue;
        }
        let mut item = Map::new();
        item.insert("name".to_owned(), Json::String(name));
        if let Some(description) = fm_description.filter(|value| !value.is_empty()) {
            item.insert("description".to_owned(), Json::String(description));
        }
        out.push(Json::Object(item));
    }
}

fn scan_skills_dir(dir: &Path, out: &mut Vec<Json>, count: &mut usize) {
    if !dir.is_dir() {
        return;
    }
    let mut entries: Vec<_> = match fs::read_dir(dir) {
        Ok(iter) => iter.filter_map(Result::ok).collect(),
        Err(_) => return,
    };
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if file_type.is_file() && file_name == "skill.md" {
            *count += 1;
            let text = fs::read_to_string(&path).unwrap_or_default();
            let (fm_name, fm_description) = parse_markdown_frontmatter(&text);
            let folder_name = path
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_owned();
            let name = fm_name.unwrap_or(folder_name);
            if name.is_empty() {
                continue;
            }
            let mut item = Map::new();
            item.insert("name".to_owned(), Json::String(name));
            if let Some(description) = fm_description.filter(|value| !value.is_empty()) {
                item.insert("description".to_owned(), Json::String(description));
            }
            out.push(Json::Object(item));
        } else if file_type.is_dir() {
            scan_skills_dir(&path, out, count);
        }
    }
}

fn hook_sources(
    root: &Path,
    manifest: &Json,
    diagnostics: &mut Vec<Json>,
) -> Vec<(PathBuf, Json, bool)> {
    let mut sources = Vec::new();
    let mut push_file = |path: PathBuf, wrapper: bool, diagnostics: &mut Vec<Json>| {
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        match serde_json::from_str::<Json>(&text) {
            Ok(raw) => sources.push((path, raw, wrapper)),
            Err(error) => diagnostics.push(json!({
                "code": "plugin_hook_invalid",
                "message": format!("Invalid plugin hooks file {}: {error}", path.display()),
                "severity": "error",
            })),
        }
    };
    match manifest.get("hooks") {
        Some(Json::Object(map)) => {
            sources.push((root.to_path_buf(), Json::Object(map.clone()), false));
        }
        Some(Json::String(path_text)) => {
            if let Some(path) = resolve_inside(root, path_text) {
                push_file(path, true, diagnostics);
            } else {
                diagnostics.push(json!({
                    "code": "plugin_component_path_invalid",
                    "message": format!("Plugin hooks path escapes plugin root: {path_text}"),
                    "severity": "error",
                }));
            }
        }
        Some(Json::Array(items)) => {
            for item in items {
                if let Some(path_text) = item.as_str() {
                    if let Some(path) = resolve_inside(root, path_text) {
                        push_file(path, true, diagnostics);
                    } else {
                        diagnostics.push(json!({
                            "code": "plugin_component_path_invalid",
                            "message": format!("Plugin hooks path escapes plugin root: {path_text}"),
                            "severity": "error",
                        }));
                    }
                }
            }
        }
        _ => {
            let standard = root.join("hooks").join("hooks.json");
            if standard.is_file() {
                push_file(standard, true, diagnostics);
            }
        }
    }
    sources
}

const SUPPORTED_HOOK_EVENTS: [&str; 12] = [
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Notification",
    "UserPromptSubmit",
    "Stop",
    "SubagentStop",
    "SubagentStart",
    "PreCompact",
    "SessionStart",
    "SessionEnd",
    "PermissionRequest",
];

fn scan_hooks(root: &Path, manifest: &Json, diagnostics: &mut Vec<Json>) -> (Vec<Json>, Vec<Json>) {
    let mut items = Vec::new();
    let mut details = Vec::new();
    for (source_path, raw, wrapper) in hook_sources(root, manifest, diagnostics) {
        let hooks_root = if wrapper {
            raw.get("hooks").cloned()
        } else {
            Some(raw.clone())
        };
        let Some(Json::Object(event_map)) = hooks_root else {
            diagnostics.push(json!({
                "code": "plugin_hook_invalid",
                "message": "Plugin hooks file must contain a hooks object",
                "severity": "error",
            }));
            continue;
        };
        for (event_name, configs) in event_map {
            if !SUPPORTED_HOOK_EVENTS.contains(&event_name.as_str()) {
                diagnostics.push(json!({
                    "code": "plugin_hook_unsupported_event",
                    "message": format!("Plugin hook event is not supported by this WitCode runtime: {event_name}"),
                    "severity": "warning",
                }));
                continue;
            }
            let Some(config_list) = configs.as_array() else {
                diagnostics.push(json!({
                    "code": "plugin_hook_invalid",
                    "message": format!("Plugin hook event must be an array: {event_name}"),
                    "severity": "error",
                }));
                continue;
            };
            for config in config_list {
                let Some(config_obj) = config.as_object() else {
                    continue;
                };
                let matcher = config_obj
                    .get("matcher")
                    .and_then(Json::as_str)
                    .map(ToOwned::to_owned);
                let Some(hooks) = config_obj.get("hooks").and_then(Json::as_array) else {
                    continue;
                };
                for hook in hooks {
                    let Some(hook_obj) = hook.as_object() else {
                        continue;
                    };
                    let hook_type = hook_obj
                        .get("type")
                        .and_then(Json::as_str)
                        .unwrap_or("command");
                    let Some(command) = hook_obj.get("command").and_then(Json::as_str) else {
                        continue;
                    };
                    if command.is_empty() {
                        continue;
                    }
                    let mut detail = Map::new();
                    detail.insert("event".to_owned(), Json::String(event_name.clone()));
                    if let Some(matcher) = &matcher {
                        detail.insert("matcher".to_owned(), Json::String(matcher.clone()));
                    }
                    detail.insert("type".to_owned(), Json::String(hook_type.to_owned()));
                    detail.insert("command".to_owned(), Json::String(command.to_owned()));
                    for key in [
                        "args",
                        "async",
                        "shell",
                        "timeout",
                        "timeoutMs",
                        "statusMessage",
                    ] {
                        if let Some(value) = hook_obj.get(key) {
                            detail.insert(key.to_owned(), value.clone());
                        }
                    }
                    detail.insert(
                        "sourcePath".to_owned(),
                        Json::String(source_path.to_string_lossy().into_owned()),
                    );
                    detail.insert("runnable".to_owned(), Json::Bool(true));
                    details.push(Json::Object(detail));

                    let mut item = Map::new();
                    item.insert("name".to_owned(), Json::String(event_name.clone()));
                    if let Some(matcher) = &matcher {
                        item.insert("description".to_owned(), Json::String(matcher.clone()));
                    }
                    items.push(Json::Object(item));
                }
            }
        }
    }
    (items, details)
}

fn read_mcp_servers_from_value(raw: &Json) -> Option<Map<String, Json>> {
    let object = raw.as_object()?;
    if let Some(Json::Object(servers)) = object.get("mcpServers") {
        return Some(servers.clone());
    }
    Some(object.clone())
}

/// Loads declared MCP server definitions from the manifest and `.mcp.json`.
pub fn load_mcp_server_definitions(
    root: &Path,
    manifest: &Json,
    diagnostics: &mut Vec<Json>,
) -> Map<String, Json> {
    fn load_file(root: &Path, relative: &str, diagnostics: &mut Vec<Json>) -> Map<String, Json> {
        let mut out = Map::new();
        let Some(path) = resolve_inside(root, relative) else {
            diagnostics.push(json!({
                "code": "plugin_component_path_invalid",
                "message": format!("Plugin mcpServers path escapes plugin root: {relative}"),
                "severity": "error",
            }));
            return out;
        };
        let Ok(text) = fs::read_to_string(&path) else {
            return out;
        };
        match serde_json::from_str::<Json>(&text) {
            Ok(raw) => {
                if let Some(parsed) = read_mcp_servers_from_value(&raw) {
                    for (name, value) in parsed {
                        if value.is_object() {
                            out.insert(name, value);
                        }
                    }
                }
            }
            Err(error) => diagnostics.push(json!({
                "code": "plugin_mcp_invalid",
                "message": format!("Invalid MCP configuration {}: {error}", path.display()),
                "severity": "error",
            })),
        }
        out
    }
    let mut servers = Map::new();
    match manifest.get("mcpServers") {
        Some(Json::Object(inline)) => {
            for (name, value) in inline {
                if value.is_object() {
                    servers.insert(name.clone(), value.clone());
                }
            }
        }
        Some(Json::String(relative)) => {
            for (name, value) in load_file(root, relative, diagnostics) {
                servers.insert(name, value);
            }
        }
        Some(Json::Array(items)) => {
            for item in items {
                if let Some(relative) = item.as_str() {
                    for (name, value) in load_file(root, relative, diagnostics) {
                        servers.insert(name, value);
                    }
                }
            }
        }
        _ => {}
    }
    // `.mcp.json` servers are always picked up when present; explicit manifest entries win.
    if root.join(".mcp.json").is_file() {
        for (name, value) in load_file(root, ".mcp.json", diagnostics) {
            servers.entry(name).or_insert(value);
        }
    }
    servers
}

/// Outcome of enumerating a plugin's components.
#[derive(Debug, Clone, Default)]
pub struct PluginScan {
    pub components: Vec<Json>,
    pub hook_details: Vec<Json>,
    pub declared_mcp_server_names: Vec<String>,
    pub skill_count: usize,
    pub skill_root_count: usize,
    pub command_root_count: usize,
}

/// Enumerates agents, commands, skills, hooks and MCP servers of a plugin root.
pub fn scan_plugin_components(
    root: &Path,
    manifest: &Json,
    diagnostics: &mut Vec<Json>,
) -> PluginScan {
    let mut agents = Vec::new();
    for dir in resolve_component_roots(root, manifest, "agents", diagnostics) {
        scan_markdown_dir(&dir, &mut agents);
    }
    let mut commands = Vec::new();
    let command_roots = resolve_component_roots(root, manifest, "commands", diagnostics);
    for dir in &command_roots {
        scan_markdown_dir(dir, &mut commands);
    }
    let mut skills = Vec::new();
    let mut skill_count = 0usize;
    let skill_roots = resolve_component_roots(root, manifest, "skills", diagnostics);
    for dir in &skill_roots {
        scan_skills_dir(dir, &mut skills, &mut skill_count);
    }
    let (hook_items, hook_details) = scan_hooks(root, manifest, diagnostics);
    let mcp_servers = load_mcp_server_definitions(root, manifest, diagnostics);
    let mut mcp_items = Vec::new();
    let mut declared_mcp = Vec::new();
    for (name, value) in &mcp_servers {
        declared_mcp.push(name.clone());
        let mut item = Map::new();
        item.insert("name".to_owned(), Json::String(name.clone()));
        if let Some(description) = value
            .get("description")
            .and_then(Json::as_str)
            .filter(|text| !text.is_empty())
        {
            item.insert(
                "description".to_owned(),
                Json::String(description.to_owned()),
            );
        }
        mcp_items.push(Json::Object(item));
    }

    let mut components = Vec::new();
    for (kind, items) in [
        ("agent", agents),
        ("command", commands),
        ("skill", skills),
        ("hook", hook_items),
        ("mcp", mcp_items),
    ] {
        if items.is_empty() {
            continue;
        }
        components.push(json!({ "kind": kind, "items": items }));
    }

    PluginScan {
        components,
        hook_details,
        declared_mcp_server_names: declared_mcp,
        skill_count,
        skill_root_count: skill_roots.len(),
        command_root_count: command_roots.len(),
    }
}
