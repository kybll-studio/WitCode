//! Bounded, read-only MCP configuration loading for the Web remote control
//! loadMcpFromUserDirectory platform method.
//!
//! Mirrors the record shape and precedence of platform::mcp::load_mcp_with_roots while closing
//! the P2a M2 gaps:
//!
//! - only regular files are read (symlinks, directories/FIFOs and other special files are
//!   rejected before opening, so a remote request can never block on a FIFO or follow a link);
//! - reads are bounded to MAX_MCP_CONFIG_BYTES (metadata pre-check plus Read::take);
//! - the legacy enable flag is migrated in memory only; the file on disk is never modified by
//!   this read path;
//! - error strings are fixed category messages that never include absolute paths or OS errors.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::platform::mcp::{
    self, LoadMcpRequest, McpDescriptor, McpUserRoots, AGENTS_DESCRIPTOR, WITCODE_DESCRIPTOR,
};

/// Upper bound for MCP config files read on behalf of a remote platform request.
pub(super) const MAX_MCP_CONFIG_BYTES: usize = 1024 * 1024;

const LEGACY_ENABLE_KEY: &str = "enable";
const ENABLED_KEY: &str = "enabled";

const ERROR_MCP_NOT_REGULAR: &str = "MCP config path is not a regular file";
const ERROR_MCP_TOO_LARGE: &str = "MCP config file exceeds the size limit";
const ERROR_MCP_READ: &str = "failed to read MCP config file";
const ERROR_MCP_PARSE: &str = "failed to parse MCP config file";
const ERROR_MCP_HOST_UNAVAILABLE: &str = "unable to resolve home directory";

// No-follow open flags (no libc dependency): O_NOFOLLOW is 0x20000 on Linux/Android and 0x0100
// on macOS/BSD; Windows uses FILE_FLAG_OPEN_REPARSE_POINT and inspects the reparse attribute.
#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const OPEN_NOFOLLOW_FLAG: i32 = 0x20000;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const OPEN_NOFOLLOW_FLAG: i32 = 0x0100;
#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const ELOOP_ERRNO: i32 = 40;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const ELOOP_ERRNO: i32 = 62;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Loads user and (optionally) workspace MCP configs without touching the host filesystem
/// beyond bounded reads.
pub(super) fn load_user_mcp_readonly(request: &LoadMcpRequest) -> Result<Value, String> {
    let roots = mcp::resolve_user_roots().ok_or_else(|| ERROR_MCP_HOST_UNAVAILABLE.to_owned())?;
    load_user_mcp_readonly_with_roots(&roots, request)
}

/// Testable entry point with explicit roots (same semantics as load_mcp_with_roots).
pub(super) fn load_user_mcp_readonly_with_roots(
    roots: &McpUserRoots,
    request: &LoadMcpRequest,
) -> Result<Value, String> {
    let mut servers = Vec::new();
    if let Some(workspace) = request.workspace_path.as_deref() {
        servers.extend(read_preferred_servers("workspace", Some(workspace), roots)?);
    }
    servers.extend(read_preferred_servers(
        "user",
        request.workspace_path.as_deref(),
        roots,
    )?);
    Ok(json!({ "servers": servers }))
}

fn read_preferred_servers(
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
) -> Result<Vec<Value>, String> {
    let witcode_servers =
        read_directory_servers_from_file(&WITCODE_DESCRIPTOR, scope, workspace_path, roots)?;
    if !witcode_servers.is_empty() {
        return Ok(witcode_servers);
    }
    read_directory_servers_from_file(&AGENTS_DESCRIPTOR, scope, workspace_path, roots)
}

fn read_directory_servers_from_file(
    descriptor: &'static McpDescriptor,
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
) -> Result<Vec<Value>, String> {
    let file_path = build_directory_config_path(descriptor, scope, workspace_path, roots)?;
    let parent_levels = if scope == "user" {
        descriptor.user_segments.len()
    } else {
        descriptor.workspace_segments.len()
    };
    check_parent_chain(&file_path, parent_levels)?;
    let Some(raw) = read_bounded_config_file(&file_path)? else {
        return Ok(Vec::new());
    };
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| ERROR_MCP_PARSE.to_owned())?;
    let empty = Map::new();
    let parsed_object = parsed.as_object().unwrap_or(&empty);
    // In-memory parity with the host load path: legacy enable is normalized in the returned
    // records only; no write-back happens on this read-only path.
    let server_map =
        migrate_legacy_enable_flag(read_server_map(parsed_object, descriptor.config_key));

    let location = build_location_value(descriptor, scope, workspace_path, roots)?;
    let file_path_string = file_path.to_string_lossy().into_owned();
    let mut records = Vec::with_capacity(server_map.len());
    for (name, config) in server_map {
        let Some(config_object) = config.as_object() else {
            continue;
        };
        let enabled = read_server_enabled(config_object);
        let mut record = json!({
            "source": descriptor.source,
            "scope": scope,
            "name": name,
            "config": config,
            "enabled": enabled,
            "location": location,
            "file": { "format": "json", "filePath": file_path_string },
        });
        if scope == "workspace" {
            if let (Some(workspace), Value::Object(map)) = (workspace_path, &mut record) {
                map.insert(
                    "projectPath".to_owned(),
                    Value::String(workspace.to_owned()),
                );
            }
        }
        records.push(record);
    }
    Ok(records)
}

fn metadata_is_reparse(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Stable-Rust file identity comparison. Unix compares device/inode; other platforms fall
/// back to length + modification time (the no-follow open, reparse-attribute checks and
/// post-open path re-stat cover the swap cases without unstable std handle APIs).
fn same_file_identity(before: &Metadata, after: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.len() == after.len();
    }
    #[cfg(not(unix))]
    {
        before.len() == after.len() && before.modified().ok() == after.modified().ok()
    }
}

fn open_no_follow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(OPEN_NOFOLLOW_FLAG);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

/// Rejects symlinked/reparse/non-directory parents among the `levels` directories directly
/// above the config file (the descriptor scope directories, e.g. `.witcode/cli` or `.agents`).
fn check_parent_chain(path: &Path, levels: usize) -> Result<(), String> {
    let mut current = match path.parent() {
        Some(parent) => parent,
        None => return Ok(()),
    };
    for _ in 0..levels {
        let metadata = match fs::symlink_metadata(current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(ERROR_MCP_READ.to_owned()),
        };
        if metadata_is_reparse(&metadata) || !metadata.is_dir() {
            return Err(ERROR_MCP_NOT_REGULAR.to_owned());
        }
        current = match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => break,
        };
    }
    Ok(())
}

/// Reads a regular config file without following a final symlink: no-follow open, file
/// identity/length/size checks and a post-open path re-check close the check-then-open TOCTOU.
///
/// Returns Ok(None) when the path does not exist (matching the host loader).
fn read_bounded_config_file(path: &Path) -> Result<Option<String>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ERROR_MCP_READ.to_owned()),
    };
    if metadata_is_reparse(&metadata) || !metadata.is_file() {
        return Err(ERROR_MCP_NOT_REGULAR.to_owned());
    }
    if metadata.len() > MAX_MCP_CONFIG_BYTES as u64 {
        return Err(ERROR_MCP_TOO_LARGE.to_owned());
    }
    let file = match open_no_follow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            #[cfg(unix)]
            {
                if error.raw_os_error() == Some(ELOOP_ERRNO) {
                    return Err(ERROR_MCP_NOT_REGULAR.to_owned());
                }
            }
            let _ = &error;
            return Err(ERROR_MCP_READ.to_owned());
        }
    };
    let open_metadata = file.metadata().map_err(|_| ERROR_MCP_READ.to_owned())?;
    if metadata_is_reparse(&open_metadata) || !open_metadata.is_file() {
        return Err(ERROR_MCP_NOT_REGULAR.to_owned());
    }
    if open_metadata.len() > MAX_MCP_CONFIG_BYTES as u64 {
        return Err(ERROR_MCP_TOO_LARGE.to_owned());
    }
    if !same_file_identity(&metadata, &open_metadata) {
        return Err(ERROR_MCP_NOT_REGULAR.to_owned());
    }
    // Re-stat the path after the no-follow open to catch a swap that raced the pre-check.
    let after_metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return Err(ERROR_MCP_READ.to_owned()),
    };
    if metadata_is_reparse(&after_metadata)
        || !after_metadata.is_file()
        || !same_file_identity(&open_metadata, &after_metadata)
    {
        return Err(ERROR_MCP_NOT_REGULAR.to_owned());
    }
    let mut bytes = Vec::new();
    file.take(MAX_MCP_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ERROR_MCP_READ.to_owned())?;
    if bytes.len() > MAX_MCP_CONFIG_BYTES {
        return Err(ERROR_MCP_TOO_LARGE.to_owned());
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| ERROR_MCP_PARSE.to_owned())
}

fn build_directory_config_path(
    descriptor: &McpDescriptor,
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
) -> Result<PathBuf, String> {
    if scope == "user" {
        if descriptor.directory_source == "agents" {
            let mut path = roots.agents_home.clone();
            for segment in descriptor.user_segments {
                path.push(segment);
            }
            path.push(descriptor.file_name);
            return Ok(path);
        }
        return Ok(roots.witcode_config_file.clone());
    }
    let workspace = workspace_path
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "MCP workspace path is missing".to_owned())?;
    let mut path = PathBuf::from(workspace);
    for segment in descriptor.workspace_segments {
        path.push(segment);
    }
    path.push(descriptor.file_name);
    Ok(path)
}

fn build_location_value(
    descriptor: &McpDescriptor,
    scope: &str,
    workspace_path: Option<&str>,
    roots: &McpUserRoots,
) -> Result<Value, String> {
    let file_path = build_directory_config_path(descriptor, scope, workspace_path, roots)?;
    let directory_path = file_path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut location = json!({
        "source": descriptor.directory_source,
        "scope": if scope == "workspace" { "project" } else { "user" },
        "directoryPath": directory_path,
    });
    if let Some(workspace) = workspace_path.filter(|path| !path.is_empty()) {
        if let Value::Object(map) = &mut location {
            map.insert(
                "projectPath".to_owned(),
                Value::String(workspace.to_owned()),
            );
        }
    }
    Ok(location)
}

fn read_server_map(parsed: &Map<String, Value>, config_key: &str) -> Map<String, Value> {
    let raw = if config_key == "mcp.servers" {
        parsed
            .get("mcp")
            .and_then(Value::as_object)
            .and_then(|mcp| mcp.get("servers"))
            .and_then(Value::as_object)
    } else {
        parsed.get(config_key).and_then(Value::as_object)
    };
    let mut servers = Map::new();
    if let Some(raw) = raw {
        for (name, config) in raw {
            servers.insert(name.clone(), config.clone());
        }
    }
    servers
}

fn read_server_enabled(config: &Map<String, Value>) -> bool {
    !matches!(config.get(ENABLED_KEY), Some(Value::Bool(false)))
}

fn migrate_legacy_enable_flag(server_map: Map<String, Value>) -> Map<String, Value> {
    let mut migrated = Map::new();
    for (name, config) in server_map {
        let Value::Object(object) = config else {
            migrated.insert(name, config);
            continue;
        };
        if !object.contains_key(LEGACY_ENABLE_KEY) {
            migrated.insert(name, Value::Object(object));
            continue;
        }
        // Disabled wins when the legacy and current flags disagree (mirrors mcp.rs).
        let disabled = matches!(object.get(LEGACY_ENABLE_KEY), Some(Value::Bool(false)))
            || matches!(object.get(ENABLED_KEY), Some(Value::Bool(false)));
        let mut next = object;
        next.remove(LEGACY_ENABLE_KEY);
        next.remove(ENABLED_KEY);
        if disabled {
            next.insert(ENABLED_KEY.to_owned(), Value::Bool(false));
        }
        migrated.insert(name, Value::Object(next));
    }
    migrated
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "witcode-mcp-ro-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("temp root");
            Self { path }
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn roots(root: &Path) -> McpUserRoots {
        McpUserRoots {
            witcode_config_file: root.join(".witcode").join("cli").join("config.json"),
            agents_home: root.to_path_buf(),
        }
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent dirs");
        }
        fs::write(path, content).expect("write fixture");
    }

    #[test]
    fn legacy_enable_flag_migrates_in_memory_without_writing_disk() {
        let temp = TempRoot::new("legacy");
        let roots = roots(&temp.path);
        let raw = r#"{
            "mcp": {
                "servers": {
                    "alpha": { "command": "alpha", "enable": true },
                    "beta": { "command": "beta", "enable": false, "enabled": true },
                    "gamma": { "command": "gamma", "enabled": false, "enable": true }
                }
            }
        }"#;
        write_file(&roots.witcode_config_file, raw);
        let before = fs::read_to_string(&roots.witcode_config_file).unwrap();

        let result = load_user_mcp_readonly_with_roots(&roots, &LoadMcpRequest::default()).unwrap();
        let servers = result["servers"].as_array().expect("servers array");
        assert_eq!(servers.len(), 3);
        let by_name = |name: &str| {
            servers
                .iter()
                .find(|record| record["name"] == json!(name))
                .unwrap_or_else(|| panic!("missing server {name}"))
        };
        let alpha = by_name("alpha");
        assert_eq!(alpha["enabled"], json!(true));
        assert!(alpha["config"].get("enable").is_none());
        assert!(alpha["config"].get("enabled").is_none());
        assert_eq!(alpha["scope"], json!("user"));
        assert_eq!(alpha["location"]["scope"], json!("user"));
        assert_eq!(alpha["location"]["source"], json!("witcode"));
        assert_eq!(alpha["file"]["format"], json!("json"));
        assert_eq!(
            alpha["file"]["filePath"],
            json!(roots.witcode_config_file.to_string_lossy().into_owned())
        );

        let beta = by_name("beta");
        assert_eq!(beta["enabled"], json!(false));
        assert_eq!(beta["config"]["enabled"], json!(false));
        assert!(beta["config"].get("enable").is_none());

        // Legacy enable: true must never override an explicit enabled: false.
        let gamma = by_name("gamma");
        assert_eq!(gamma["enabled"], json!(false));
        assert_eq!(gamma["config"]["enabled"], json!(false));

        let after = fs::read_to_string(&roots.witcode_config_file).unwrap();
        assert_eq!(
            after, before,
            "read-only load must not rewrite the config file"
        );
    }

    #[test]
    fn workspace_and_agents_fallback_match_host_record_shape() {
        let temp = TempRoot::new("workspace");
        let roots = roots(&temp.path);
        let workspace = temp.path.join("ws");
        let agents_file = workspace.join(".agents").join("mcp.json");
        write_file(
            &agents_file,
            r#"{"mcpServers":{"ws-server":{"command":"run","args":["--x"]}}}"#,
        );
        let request = LoadMcpRequest {
            workspace_path: Some(workspace.to_string_lossy().into_owned()),
        };
        let result = load_user_mcp_readonly_with_roots(&roots, &request).unwrap();
        let servers = result["servers"].as_array().expect("servers array");
        assert_eq!(servers.len(), 1);
        let record = &servers[0];
        assert_eq!(record["name"], json!("ws-server"));
        assert_eq!(record["scope"], json!("workspace"));
        assert_eq!(record["enabled"], json!(true));
        assert_eq!(record["location"]["source"], json!("agents"));
        assert_eq!(record["location"]["scope"], json!("project"));
        assert_eq!(
            record["projectPath"],
            json!(workspace.to_string_lossy().into_owned())
        );
        assert_eq!(record["config"], json!({"command": "run", "args": ["--x"]}));
        assert_eq!(
            record["file"],
            json!({"format": "json", "filePath": agents_file.to_string_lossy().into_owned()})
        );
    }

    #[test]
    fn oversized_malformed_and_non_regular_configs_fail_without_leaking_paths() {
        let temp = TempRoot::new("errors");
        let roots = roots(&temp.path);
        let root_text = temp.path.to_string_lossy().into_owned();

        // Oversized file (metadata pre-check; no unbounded read).
        let padding = "a".repeat(MAX_MCP_CONFIG_BYTES + 16);
        write_file(
            &roots.witcode_config_file,
            &format!(r#"{{"mcp":{{"servers":{{"s":{{"command":"{padding}"}}}}}}}}"#),
        );
        let error = load_user_mcp_readonly_with_roots(&roots, &LoadMcpRequest::default())
            .expect_err("oversized config must fail");
        assert_eq!(error, ERROR_MCP_TOO_LARGE);
        assert!(!error.contains(&root_text));

        // Malformed JSON.
        write_file(&roots.witcode_config_file, "{not-json");
        let error = load_user_mcp_readonly_with_roots(&roots, &LoadMcpRequest::default())
            .expect_err("malformed config must fail");
        assert_eq!(error, ERROR_MCP_PARSE);
        assert!(!error.contains(&root_text));

        // Directory at the config path is rejected as non-regular.
        fs::remove_file(&roots.witcode_config_file).unwrap();
        fs::create_dir_all(&roots.witcode_config_file).unwrap();
        let error = load_user_mcp_readonly_with_roots(&roots, &LoadMcpRequest::default())
            .expect_err("directory config path must fail");
        assert_eq!(error, ERROR_MCP_NOT_REGULAR);
        assert!(!error.contains(&root_text));
        fs::remove_dir_all(&roots.witcode_config_file).unwrap();

        // Symlink at the config path is rejected (skipped when the OS denies symlink creation).
        let target = temp.path.join("target.json");
        write_file(&target, r#"{"mcp":{"servers":{"s":{"command":"x"}}}}"#);
        if create_file_symlink(&target, &roots.witcode_config_file) {
            let error = load_user_mcp_readonly_with_roots(&roots, &LoadMcpRequest::default())
                .expect_err("symlinked config must fail");
            assert_eq!(error, ERROR_MCP_NOT_REGULAR);
            assert!(!error.contains(&root_text));
        }
    }

    #[test]
    fn parent_directory_symlink_is_rejected_before_reading() {
        let temp = TempRoot::new("parent-link");
        let roots = roots(&temp.path);
        let root_text = temp.path.to_string_lossy().into_owned();

        // User scope: ~/.witcode/cli is a symlink to a directory holding a valid config.
        let real_cli = temp.path.join("real-cli");
        fs::create_dir_all(&real_cli).unwrap();
        write_file(
            &real_cli.join("config.json"),
            r#"{"mcp":{"servers":{"s":{"command":"x"}}}}"#,
        );
        fs::create_dir_all(temp.path.join(".witcode")).unwrap();
        let cli_link = temp.path.join(".witcode").join("cli");
        if create_dir_symlink(&real_cli, &cli_link) {
            let error = load_user_mcp_readonly_with_roots(&roots, &LoadMcpRequest::default())
                .expect_err("symlinked parent directory must be rejected");
            assert_eq!(error, ERROR_MCP_NOT_REGULAR);
            assert!(!error.contains(&root_text));
        }

        // Workspace scope: <workspace>/.agents is a symlink to a directory holding a config.
        let workspace = temp.path.join("ws");
        fs::create_dir_all(&workspace).unwrap();
        let real_agents = temp.path.join("real-agents");
        fs::create_dir_all(&real_agents).unwrap();
        write_file(
            &real_agents.join("mcp.json"),
            r#"{"mcpServers":{"s":{"command":"x"}}}"#,
        );
        let agents_link = workspace.join(".agents");
        if create_dir_symlink(&real_agents, &agents_link) {
            let request = LoadMcpRequest {
                workspace_path: Some(workspace.to_string_lossy().into_owned()),
            };
            let error = load_user_mcp_readonly_with_roots(&roots, &request)
                .expect_err("symlinked workspace parent directory must be rejected");
            assert_eq!(error, ERROR_MCP_NOT_REGULAR);
            assert!(!error.contains(&root_text));
        }
    }

    #[cfg(unix)]
    fn create_dir_symlink(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn create_dir_symlink(target: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }

    #[cfg(not(any(unix, windows)))]
    fn create_dir_symlink(_target: &Path, _link: &Path) -> bool {
        false
    }

    #[cfg(unix)]
    fn create_file_symlink(target: &Path, link: &Path) -> bool {
        if let Some(parent) = link.parent() {
            let _ = fs::create_dir_all(parent);
        }
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn create_file_symlink(target: &Path, link: &Path) -> bool {
        if let Some(parent) = link.parent() {
            let _ = fs::create_dir_all(parent);
        }
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }

    #[cfg(not(any(unix, windows)))]
    fn create_file_symlink(_target: &Path, _link: &Path) -> bool {
        false
    }
}
