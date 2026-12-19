//! Saved workflow methods (`<workspace>/.witcode/workflows/<name>.dwf.ts` for
//! project scope, `~/.witcode/workflows/<name>.dwf.ts` for global scope, with
//! `/* witcode-workflow` YAML frontmatter + script body).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value as Json};
use witcode_rpc::{Error, Value};

use crate::service::WitCodeAgentService;
use crate::wire::{
    invalid_params, ok, opt_bool, opt_i64, plain, req_non_empty_str, WorkspaceTarget,
};

const WORKFLOW_SUFFIX: &str = ".dwf.ts";
const ARG_TYPES: [&str; 4] = ["string", "number", "boolean", "json"];

pub(crate) async fn handle(
    _service: Arc<WitCodeAgentService>,
    method: &str,
    params: Json,
) -> Result<Value, Error> {
    match method {
        "listSavedWorkflows" => list_saved_workflows(&params),
        "getSavedWorkflow" => get_saved_workflow(&params),
        "deleteSavedWorkflow" => delete_saved_workflow(&params),
        "moveSavedWorkflow" => move_saved_workflow(&params),
        "updateSavedWorkflowMeta" => update_saved_workflow_meta(&params),
        "listSavedWorkflowRuns" => list_saved_workflow_runs(&params),
        "saveSavedWorkflowFromRun" => save_saved_workflow_from_run(&params),
        "findSavedWorkflowForRun" => find_saved_workflow_for_run(&params),
        other => Err(crate::wire::method_not_found(other)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Project,
    Global,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Global => "global",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct WorkflowArg {
    ty: String,
    description: Option<String>,
    required: Option<bool>,
    default: Option<Json>,
}

#[derive(Debug, Clone, Default)]
struct WorkflowMeta {
    description: String,
    when_to_use: Option<String>,
    args: Vec<(String, WorkflowArg)>,
}

fn global_workflows_dir() -> PathBuf {
    let home = witcode_storage::paths::system_home_dir()
        .or_else(|_| std::env::var("HOME").map(PathBuf::from))
        .or_else(|_| std::env::var("USERPROFILE").map(PathBuf::from))
        .unwrap_or_else(|_| PathBuf::from("."));
    home.join(".witcode").join("workflows")
}

fn project_workflows_dir(workspace_path: &str) -> PathBuf {
    PathBuf::from(workspace_path)
        .join(".witcode")
        .join("workflows")
}

fn parse_scope(params: &Json) -> Result<Option<Scope>, Error> {
    match params.get("scope") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(value)) if value == "project" => Ok(Some(Scope::Project)),
        Some(Json::String(value)) if value == "global" => Ok(Some(Scope::Global)),
        Some(_) => Err(invalid_params("scope must be project or global")),
    }
}

fn optional_target(params: &Json) -> Option<WorkspaceTarget> {
    WorkspaceTarget::from_params(params).ok()
}

fn dir_for_scope(scope: Scope, target: Option<&WorkspaceTarget>) -> Option<PathBuf> {
    match scope {
        Scope::Project => target.map(|target| project_workflows_dir(&target.workspace_path)),
        Scope::Global => Some(global_workflows_dir()),
    }
}

fn valid_workflow_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 || name.chars().all(|c| c == '.') {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

#[derive(Debug)]
struct ParsedWorkflow {
    meta: WorkflowMeta,
    script: String,
}

fn parse_scalar(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.starts_with('"') {
        if !raw.ends_with('"') || raw.len() < 2 {
            return Err("unterminated double-quoted string".to_string());
        }
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Ok(code) = u32::from_str_radix(&hex, 16) {
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                    }
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => return Err("dangling escape in string".to_string()),
                }
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else if raw.starts_with('\'') {
        if !raw.ends_with('\'') || raw.len() < 2 {
            return Err("unterminated single-quoted string".to_string());
        }
        Ok(raw[1..raw.len() - 1].replace("''", "'"))
    } else {
        Ok(raw.to_string())
    }
}

fn parse_default_value(raw: &str, ty: &str) -> Result<Json, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("default value is empty".to_string());
    }
    let first = raw.chars().next().unwrap_or(' ');
    if first == '{' || first == '[' || first == '"' || first == '\'' {
        if first == '"' || first == '\'' {
            return Ok(Json::String(parse_scalar(raw)?));
        }
        return serde_json::from_str::<Json>(raw)
            .map_err(|error| format!("invalid default JSON: {error}"));
    }
    match ty {
        "number" => raw
            .parse::<f64>()
            .map(|number| json!(number))
            .map_err(|_| format!("invalid number default: {raw}")),
        "boolean" => match raw {
            "true" => Ok(Json::Bool(true)),
            "false" => Ok(Json::Bool(false)),
            _ => Err(format!("invalid boolean default: {raw}")),
        },
        "json" => serde_json::from_str::<Json>(raw)
            .map_err(|error| format!("invalid JSON default: {error}")),
        _ => Ok(Json::String(raw.to_string())),
    }
}

fn parse_workflow(content: &str) -> Result<ParsedWorkflow, String> {
    let mut lines: Vec<&str> = content.split('\n').collect();
    // Strip trailing '\r' (CRLF files).
    for line in lines.iter_mut() {
        *line = line.strip_suffix('\r').unwrap_or(line);
    }
    let Some(first_index) = lines.iter().position(|line| !line.trim().is_empty()) else {
        return Err("workflow file is empty".to_string());
    };
    if lines[first_index].trim() != "/* witcode-workflow" {
        return Err("missing /* witcode-workflow header".to_string());
    }
    let Some(close_offset) = lines[first_index + 1..]
        .iter()
        .position(|line| line.trim() == "*/")
    else {
        return Err("missing */ frontmatter terminator".to_string());
    };
    let close_index = first_index + 1 + close_offset;
    let yaml_lines: Vec<&str> = lines[first_index + 1..close_index].to_vec();
    let script = lines[close_index + 1..].join("\n");

    let meta = parse_meta_yaml(&yaml_lines)?;
    if meta.description.trim().is_empty() {
        return Err("frontmatter description is required".to_string());
    }
    Ok(ParsedWorkflow { meta, script })
}

fn indentation(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ').count()
}

fn parse_meta_yaml(lines: &[&str]) -> Result<WorkflowMeta, String> {
    let mut meta = WorkflowMeta::default();
    let mut index = 0usize;
    let mut saw_description = false;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            index += 1;
            continue;
        }
        if indentation(line) != 0 {
            return Err(format!("unexpected indentation at line {}", index + 1));
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(format!("expected key: value at line {}", index + 1));
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "description" | "whenToUse" => {
                let text = if value == "|" || value == "|-" || value == ">" || value == ">-" {
                    let folded = value.starts_with('>');
                    let mut collected: Vec<String> = Vec::new();
                    index += 1;
                    while index < lines.len() {
                        let next = lines[index];
                        if next.trim().is_empty() {
                            collected.push(String::new());
                            index += 1;
                            continue;
                        }
                        if indentation(next) == 0 {
                            break;
                        }
                        collected.push(next.trim_start().to_string());
                        index += 1;
                    }
                    while collected
                        .last()
                        .map(|line| line.is_empty())
                        .unwrap_or(false)
                    {
                        collected.pop();
                    }
                    if folded {
                        collected.join(" ")
                    } else {
                        collected.join("\n")
                    }
                } else {
                    index += 1;
                    parse_scalar(value)?
                };
                if key == "description" {
                    saw_description = true;
                    meta.description = text;
                } else if !text.is_empty() {
                    meta.when_to_use = Some(text);
                }
            }
            "args" => {
                index += 1;
                if value == "{}" {
                    continue;
                }
                if !value.is_empty() {
                    return Err("args must be a block mapping".to_string());
                }
                while index < lines.len() {
                    let line = lines[index];
                    if line.trim().is_empty() || line.trim_start().starts_with('#') {
                        index += 1;
                        continue;
                    }
                    let indent = indentation(line);
                    if indent == 0 {
                        break;
                    }
                    if indent != 2 {
                        return Err(format!(
                            "argument mapping must be indented by 2 spaces at line {}",
                            index + 1
                        ));
                    }
                    let trimmed = line.trim();
                    let Some((name, rest)) = trimmed.split_once(':') else {
                        return Err(format!("expected argument name at line {}", index + 1));
                    };
                    let name = parse_scalar(name.trim())?;
                    if name.is_empty() {
                        return Err(format!("argument name is empty at line {}", index + 1));
                    }
                    if !rest.trim().is_empty() {
                        return Err(format!(
                            "argument `{name}` must be a mapping at line {}",
                            index + 1
                        ));
                    }
                    index += 1;
                    let mut arg = WorkflowArg {
                        ty: "string".to_string(),
                        ..Default::default()
                    };
                    let mut saw_type = false;
                    while index < lines.len() {
                        let prop_line = lines[index];
                        if prop_line.trim().is_empty() || prop_line.trim_start().starts_with('#') {
                            index += 1;
                            continue;
                        }
                        let prop_indent = indentation(prop_line);
                        if prop_indent <= 2 {
                            break;
                        }
                        let trimmed_prop = prop_line.trim();
                        let Some((prop_key, prop_value)) = trimmed_prop.split_once(':') else {
                            return Err(format!(
                                "expected argument property at line {}",
                                index + 1
                            ));
                        };
                        let prop_key = prop_key.trim();
                        let prop_value = prop_value.trim();
                        match prop_key {
                            "type" => {
                                let ty = parse_scalar(prop_value)?;
                                if !ARG_TYPES.contains(&ty.as_str()) {
                                    return Err(format!(
                                        "argument `{name}` has unsupported type `{ty}`"
                                    ));
                                }
                                arg.ty = ty;
                                saw_type = true;
                            }
                            "description" => {
                                arg.description = Some(parse_scalar(prop_value)?);
                            }
                            "required" => {
                                arg.required = Some(match prop_value {
                                    "true" => true,
                                    "false" => false,
                                    other => {
                                        return Err(format!(
                                            "argument `{name}` required must be true or false (got `{other}`)"
                                        ))
                                    }
                                });
                            }
                            "default" => {
                                arg.default = Some(parse_default_value(prop_value, &arg.ty)?);
                            }
                            _ => {}
                        }
                        index += 1;
                    }
                    if !saw_type {
                        return Err(format!("argument `{name}` is missing type"));
                    }
                    meta.args.push((name, arg));
                }
            }
            _ => return Err(format!("unsupported frontmatter key `{key}`")),
        }
    }
    if !saw_description {
        return Err("frontmatter description is required".to_string());
    }
    Ok(meta)
}

fn yaml_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{}\"", value))
}

fn serialize_meta(meta: &WorkflowMeta) -> String {
    let mut out = String::new();
    out.push_str(&format!("description: {}\n", yaml_quote(&meta.description)));
    if let Some(when_to_use) = &meta.when_to_use {
        out.push_str(&format!("whenToUse: {}\n", yaml_quote(when_to_use)));
    }
    if !meta.args.is_empty() {
        out.push_str("args:\n");
        for (name, arg) in &meta.args {
            out.push_str(&format!("  {name}:\n"));
            out.push_str(&format!("    type: {}\n", arg.ty));
            if let Some(description) = &arg.description {
                out.push_str(&format!("    description: {}\n", yaml_quote(description)));
            }
            if let Some(required) = arg.required {
                out.push_str(&format!("    required: {required}\n"));
            }
            if let Some(default) = &arg.default {
                let text = match default {
                    Json::String(value) => yaml_quote(value),
                    other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
                };
                out.push_str(&format!("    default: {text}\n"));
            }
        }
    }
    out
}

fn serialize_workflow(meta: &WorkflowMeta, script: &str) -> String {
    format!(
        "/* witcode-workflow\n{}*/\n{}",
        serialize_meta(meta),
        script
    )
}

fn meta_to_json(meta: &WorkflowMeta) -> Json {
    let mut map = Map::new();
    map.insert(
        "description".to_string(),
        Json::String(meta.description.clone()),
    );
    if let Some(when_to_use) = &meta.when_to_use {
        map.insert("whenToUse".to_string(), Json::String(when_to_use.clone()));
    }
    if !meta.args.is_empty() {
        let mut args = Map::new();
        for (name, arg) in &meta.args {
            let mut entry = Map::new();
            entry.insert("type".to_string(), Json::String(arg.ty.clone()));
            if let Some(description) = &arg.description {
                entry.insert("description".to_string(), Json::String(description.clone()));
            }
            if let Some(required) = arg.required {
                entry.insert("required".to_string(), Json::Bool(required));
            }
            if let Some(default) = &arg.default {
                entry.insert("default".to_string(), default.clone());
            }
            args.insert(name.clone(), Json::Object(entry));
        }
        map.insert("args".to_string(), Json::Object(args));
    }
    Json::Object(map)
}

fn meta_from_json(value: &Json) -> Result<WorkflowMeta, String> {
    let Some(obj) = value.as_object() else {
        return Err("meta must be an object".to_string());
    };
    let description = obj
        .get("description")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "meta.description must be a non-empty string".to_string())?
        .to_string();
    let when_to_use = match obj.get("whenToUse") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => Some(text.clone()),
        Some(_) => return Err("meta.whenToUse must be a string".to_string()),
    };
    let mut args = Vec::new();
    if let Some(args_value) = obj.get("args") {
        if !args_value.is_null() {
            let Some(args_obj) = args_value.as_object() else {
                return Err("meta.args must be an object".to_string());
            };
            for (name, entry) in args_obj {
                let Some(entry_obj) = entry.as_object() else {
                    return Err(format!("meta.args.{name} must be an object"));
                };
                let ty = entry_obj
                    .get("type")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string();
                if !ARG_TYPES.contains(&ty.as_str()) {
                    return Err(format!(
                        "meta.args.{name}.type must be string, number, boolean or json"
                    ));
                }
                let description = match entry_obj.get("description") {
                    None | Some(Json::Null) => None,
                    Some(Json::String(text)) => Some(text.clone()),
                    Some(_) => {
                        return Err(format!("meta.args.{name}.description must be a string"))
                    }
                };
                let required = match entry_obj.get("required") {
                    None | Some(Json::Null) => None,
                    Some(Json::Bool(value)) => Some(*value),
                    Some(_) => return Err(format!("meta.args.{name}.required must be a boolean")),
                };
                let default = entry_obj.get("default").cloned();
                args.push((
                    name.clone(),
                    WorkflowArg {
                        ty,
                        description,
                        required,
                        default,
                    },
                ));
            }
        }
    }
    Ok(WorkflowMeta {
        description,
        when_to_use,
        args,
    })
}

struct FoundWorkflow {
    name: String,
    path: PathBuf,
    scope: Scope,
    meta: Json,
    script: String,
}

enum LookupError {
    InvalidName,
    NotFound,
    ParseError(String),
    ReadError(String),
}

fn read_workflow_file(name: &str, scope: Scope, dir: &Path) -> Result<FoundWorkflow, LookupError> {
    let path = dir.join(format!("{name}{WORKFLOW_SUFFIX}"));
    let bytes = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(LookupError::NotFound)
        }
        Err(error) => return Err(LookupError::ReadError(error.to_string())),
    };
    let parsed = parse_workflow(&bytes).map_err(LookupError::ParseError)?;
    Ok(FoundWorkflow {
        name: name.to_string(),
        path,
        scope,
        meta: meta_to_json(&parsed.meta),
        script: parsed.script,
    })
}

fn candidate_scopes(
    requested: Option<Scope>,
    target: Option<&WorkspaceTarget>,
) -> Vec<(Scope, PathBuf)> {
    let mut out = Vec::new();
    match requested {
        Some(Scope::Project) => {
            if let Some(dir) = dir_for_scope(Scope::Project, target) {
                out.push((Scope::Project, dir));
            }
        }
        Some(Scope::Global) => out.push((Scope::Global, global_workflows_dir())),
        None => {
            if let Some(dir) = dir_for_scope(Scope::Project, target) {
                out.push((Scope::Project, dir));
            }
            out.push((Scope::Global, global_workflows_dir()));
        }
    }
    out
}

fn lookup_workflow(
    name: &str,
    requested: Option<Scope>,
    target: Option<&WorkspaceTarget>,
) -> Result<FoundWorkflow, LookupError> {
    if !valid_workflow_name(name) {
        return Err(LookupError::InvalidName);
    }
    let mut last_error = LookupError::NotFound;
    for (scope, dir) in candidate_scopes(requested, target) {
        match read_workflow_file(name, scope, &dir) {
            Ok(found) => return Ok(found),
            Err(LookupError::NotFound) => continue,
            Err(LookupError::ReadError(_)) => {
                // Project read error should surface rather than silently fall
                // back to a shadowed global file.
                return read_workflow_file(name, scope, &dir);
            }
            Err(error) => {
                last_error = error;
                break;
            }
        }
    }
    Err(last_error)
}

fn failure(reason: &str, path: Option<&Path>, detail: Option<&str>) -> Json {
    let mut map = Map::new();
    map.insert("ok".to_string(), Json::Bool(false));
    map.insert("reason".to_string(), Json::String(reason.to_string()));
    if let Some(path) = path {
        map.insert(
            "path".to_string(),
            Json::String(path.to_string_lossy().to_string()),
        );
    }
    if let Some(detail) = detail {
        map.insert("detail".to_string(), Json::String(detail.to_string()));
    }
    Json::Object(map)
}

fn lookup_failure(error: LookupError) -> Json {
    match error {
        LookupError::InvalidName => failure("invalid_name", None, None),
        LookupError::NotFound => failure("not_found", None, None),
        LookupError::ParseError(detail) => failure("parse_error", None, Some(&detail)),
        LookupError::ReadError(detail) => failure("read_error", None, Some(&detail)),
    }
}

fn list_saved_workflows(params: &Json) -> Result<Value, Error> {
    let scope = parse_scope(params)?;
    let target = optional_target(params);
    if scope == Some(Scope::Project) && target.is_none() {
        return Err(invalid_params(
            "workspacePath is required for project scope",
        ));
    }
    let mut workflows: Vec<Json> = Vec::new();
    let mut invalid: Vec<Json> = Vec::new();
    let mut primary_dir: Option<PathBuf> = None;
    for (scope_value, dir) in candidate_scopes(scope, target.as_ref()) {
        if primary_dir.is_none() && (scope_value == Scope::Project || scope != Some(Scope::Global))
        {
            primary_dir = Some(dir.clone());
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name.ends_with(WORKFLOW_SUFFIX))
                    .unwrap_or(false)
            })
            .collect();
        files.sort();
        for path in files {
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_string();
            let name = file_name
                .strip_suffix(WORKFLOW_SUFFIX)
                .unwrap_or(&file_name)
                .to_string();
            let path_text = path.to_string_lossy().to_string();
            if !valid_workflow_name(&name) {
                invalid.push(json!({"path": path_text, "reason": "invalid_name"}));
                continue;
            }
            match std::fs::read_to_string(&path) {
                Err(error) => {
                    invalid.push(json!({"path": path_text, "reason": "read_error", "detail": error.to_string()}));
                }
                Ok(content) => match parse_workflow(&content) {
                    Err(detail) => {
                        invalid.push(
                            json!({"path": path_text, "reason": "parse_error", "detail": detail}),
                        );
                    }
                    Ok(parsed) => {
                        let mut entry = Map::new();
                        entry.insert("name".to_string(), Json::String(name));
                        entry.insert(
                            "description".to_string(),
                            Json::String(parsed.meta.description.clone()),
                        );
                        if let Some(when_to_use) = &parsed.meta.when_to_use {
                            entry
                                .insert("whenToUse".to_string(), Json::String(when_to_use.clone()));
                        }
                        let meta_json = meta_to_json(&parsed.meta);
                        if let Some(args) = meta_json.get("args") {
                            entry.insert("args".to_string(), args.clone());
                        }
                        entry.insert(
                            "scope".to_string(),
                            Json::String(scope_value.as_str().to_string()),
                        );
                        entry.insert("path".to_string(), Json::String(path_text));
                        workflows.push(Json::Object(entry));
                    }
                },
            }
        }
    }
    let default_dir = dir_for_scope(Scope::Global, target.as_ref())
        .map(|dir| dir.to_string_lossy().to_string())
        .unwrap_or_default();
    let dir = primary_dir
        .map(|dir| dir.to_string_lossy().to_string())
        .unwrap_or(default_dir);
    ok(json!({
        "workflows": workflows,
        "invalid": invalid,
        "dir": dir,
    }))
}

fn get_saved_workflow(params: &Json) -> Result<Value, Error> {
    let name = req_non_empty_str(params, "name")?.to_string();
    let scope = parse_scope(params)?;
    let target = optional_target(params);
    if scope == Some(Scope::Project) && target.is_none() {
        return Err(invalid_params(
            "workspacePath is required for project scope",
        ));
    }
    match lookup_workflow(&name, scope, target.as_ref()) {
        Ok(found) => ok(json!({
            "ok": true,
            "name": found.name,
            "path": found.path.to_string_lossy().to_string(),
            "scope": found.scope.as_str(),
            "meta": found.meta,
            "script": found.script,
        })),
        Err(error) => ok(lookup_failure(error)),
    }
}

fn delete_saved_workflow(params: &Json) -> Result<Value, Error> {
    let name = req_non_empty_str(params, "name")?.to_string();
    let scope = parse_scope(params)?;
    let target = optional_target(params);
    if !valid_workflow_name(&name) {
        return ok(failure("invalid_name", None, None));
    }
    for (scope_value, dir) in candidate_scopes(scope, target.as_ref()) {
        let path = dir.join(format!("{name}{WORKFLOW_SUFFIX}"));
        match std::fs::remove_file(&path) {
            Ok(()) => {
                return ok(json!({
                    "ok": true,
                    "path": path.to_string_lossy().to_string(),
                }));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                if scope == Some(scope_value) {
                    return ok(failure("not_found", Some(&path), None));
                }
                continue;
            }
            Err(error) => {
                return ok(failure("read_error", Some(&path), Some(&error.to_string())));
            }
        }
    }
    ok(failure("not_found", None, None))
}

fn update_saved_workflow_meta(params: &Json) -> Result<Value, Error> {
    let name = req_non_empty_str(params, "name")?.to_string();
    let scope = parse_scope(params)?;
    let target = optional_target(params);
    let meta_value = params
        .get("meta")
        .ok_or_else(|| invalid_params("meta must be an object"))?;
    let found = match lookup_workflow(&name, scope, target.as_ref()) {
        Ok(found) => found,
        Err(LookupError::InvalidName) => {
            // Invalid name / meta validation order: check meta first when name is valid.
            return ok(failure("invalid_name", None, None));
        }
        Err(error) => return ok(lookup_failure(error)),
    };
    let meta = match meta_from_json(meta_value) {
        Ok(meta) => meta,
        Err(detail) => return ok(failure("parse_error", Some(&found.path), Some(&detail))),
    };
    let content = serialize_workflow(&meta, &found.script);
    match std::fs::write(&found.path, content) {
        Ok(()) => ok(json!({
            "ok": true,
            "path": found.path.to_string_lossy().to_string(),
        })),
        Err(error) => ok(failure(
            "write_error",
            Some(&found.path),
            Some(&error.to_string()),
        )),
    }
}

fn list_saved_workflow_runs(params: &Json) -> Result<Value, Error> {
    let limit = opt_i64(params, "limit").unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return Err(invalid_params("limit must be between 1 and 50"));
    }
    let _ = parse_scope(params)?;
    let _ = optional_target(params);
    // No run journal exists in the native host runtime: upstream returns
    // `{ runs: [] }` when there is no workflow journal.
    ok(json!({"runs": []}))
}

fn move_saved_workflow(params: &Json) -> Result<Value, Error> {
    let name = req_non_empty_str(params, "name")?.to_string();
    let target = WorkspaceTarget::from_params(params)?;
    if !valid_workflow_name(&name) {
        return ok(failure("invalid_name", None, None));
    }
    let from = global_workflows_dir().join(format!("{name}{WORKFLOW_SUFFIX}"));
    let to_dir = project_workflows_dir(&target.workspace_path);
    let to = to_dir.join(format!("{name}{WORKFLOW_SUFFIX}"));
    if !from.is_file() {
        return ok(failure("not_found", Some(&from), None));
    }
    if to.exists() {
        return ok(failure("target_exists", Some(&to), None));
    }
    let content = match std::fs::read(&from) {
        Ok(content) => content,
        Err(error) => return ok(failure("read_error", Some(&from), Some(&error.to_string()))),
    };
    if let Err(error) = std::fs::create_dir_all(&to_dir) {
        return ok(failure("write_error", Some(&to), Some(&error.to_string())));
    }
    if let Err(error) = std::fs::write(&to, content) {
        return ok(failure("write_error", Some(&to), Some(&error.to_string())));
    }
    if let Err(error) = std::fs::remove_file(&from) {
        let _ = std::fs::remove_file(&to);
        return ok(failure(
            "write_error",
            Some(&from),
            Some(&error.to_string()),
        ));
    }
    ok(json!({
        "ok": true,
        "from": from.to_string_lossy().to_string(),
        "to": to.to_string_lossy().to_string(),
    }))
}

fn save_saved_workflow_from_run(params: &Json) -> Result<Value, Error> {
    let name = req_non_empty_str(params, "name")?.to_string();
    let scope = parse_scope(params)?;
    let target = optional_target(params);
    let _overwrite = opt_bool(params, "overwrite").unwrap_or(false);
    if !valid_workflow_name(&name) {
        return ok(failure("invalid_name", None, None));
    }
    if let Some(meta_value) = params.get("meta") {
        if let Err(detail) = meta_from_json(meta_value) {
            return ok(failure("compile_failed", None, Some(&detail)));
        }
    }
    let _ = req_non_empty_str(params, "runId")?;
    // The native host has no workflow run journal, so no run script exists to
    // import; upstream returns `run_not_found` in this case.
    let _ = (scope, target);
    ok(failure("run_not_found", None, None))
}

fn find_saved_workflow_for_run(params: &Json) -> Result<Value, Error> {
    let _ = req_non_empty_str(params, "runId")?;
    let _ = parse_scope(params)?;
    let _ = optional_target(params);
    // No run journal: upstream returns an empty object.
    ok(json!({}))
}

#[allow(dead_code)]
pub(crate) fn plain_error(message: &str) -> Error {
    plain(message)
}
