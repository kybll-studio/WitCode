//! `memory` service (`IMemoryService`), native port of upstream
//! `packages/services/src/memory/{memoryService,projectMemoryStableRead}.ts`.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Serialize;
use serde_json::Value as Json;
use witcode_rpc::Error;
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::{coded_error, from_io, invalid_params, plain_error, AssetResult};
use crate::util::{
    args_from_value, canonicalize_path, ensure_dir, locale_compare, path_is_inside, path_to_string,
    required_arg, to_wire, value_to_json, void_result, write_text_atomic,
};

pub const PROJECT_MEMORY_PREVIEW_LIMIT_EXCEEDED_ERROR_CODE: &str =
    "PROJECT_MEMORY_PREVIEW_LIMIT_EXCEEDED";
pub const PROJECT_MEMORY_FILE_CHANGED_ERROR_CODE: &str = "PROJECT_MEMORY_FILE_CHANGED";
const PROJECT_MEMORY_PREVIEW_MAX_BYTES: usize = 5 * 1024 * 1024;
const PROJECT_MEMORY_INDEX_FILE_NAME: &str = "MEMORY.md";
const PROJECT_MEMORY_DIRECTORY_NAME: &str = "memory";

// ── Wire types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct Memory {
    pub content: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryResult {
    pub memory: Option<Memory>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryFileSummary {
    pub name: String,
    pub path: String,
    pub kind: String,
    pub size: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryWorkspaceSummary {
    pub id: String,
    pub label: String,
    pub updated_at: f64,
    pub files: Vec<ProjectMemoryFileSummary>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemoryFileResult {
    pub content: String,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryDirectoryResult {
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct MemoryServiceOptions {
    pub paths: WitcodePaths,
}

impl MemoryServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self { paths }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(WitcodePaths::with_base_dir(base_dir))
    }
}

#[derive(Debug, Clone)]
pub struct MemoryParams {
    pub workspace_path: Option<String>,
    pub agent_id: String,
}

#[derive(Debug, Clone)]
pub struct SaveMemoryParams {
    pub workspace_path: Option<String>,
    pub agent_id: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct ReadProjectMemoryParams {
    pub workspace_id: String,
    pub file_name: String,
}

pub struct MemoryService {
    paths: WitcodePaths,
}

impl MemoryService {
    pub fn new(options: MemoryServiceOptions) -> Self {
        Self {
            paths: options.paths,
        }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(MemoryServiceOptions::with_base_dir(base_dir))
    }

    fn home_dir(&self) -> PathBuf {
        self.paths.agent_user_instructions_home_dir()
    }

    fn user_memory_dir(&self) -> PathBuf {
        self.home_dir().join(".claude").join("memory")
    }

    fn project_memories_root(&self) -> PathBuf {
        self.home_dir()
            .join(DATA_ROOT_DIR_NAME)
            .join("cli")
            .join("memories")
            .join("projects")
    }

    fn memory_file_name(&self, _agent_id: &str) -> &'static str {
        PROJECT_MEMORY_INDEX_FILE_NAME
    }

    // ── RPC dispatch ────────────────────────────────────────────────────────

    pub async fn dispatch(
        &self,
        command: &str,
        arg: &witcode_rpc::Value,
    ) -> Result<witcode_rpc::Value, Error> {
        let args = args_from_value(arg);
        match command {
            "loadMemory" => {
                let params = parse_memory_params(&args, "loadMemory")?;
                to_wire(&self.load_memory(params)?)
            }
            "saveMemory" => {
                let params = parse_save_memory_params(&args)?;
                self.save_memory(params)?;
                Ok(void_result())
            }
            "clearMemory" => {
                let params = parse_memory_params(&args, "clearMemory")?;
                self.clear_memory(params)?;
                Ok(void_result())
            }
            "getUserMemoryDirectory" => to_wire(&self.get_user_memory_directory()?),
            "listProjectMemories" => to_wire(&self.list_project_memories()?),
            "readProjectMemoryFile" => {
                let params = parse_read_project_memory_params(&args)?;
                to_wire(&self.read_project_memory_file(params)?)
            }
            other => Err(crate::util::method_not_found(other)),
        }
    }

    // ── Public API ──────────────────────────────────────────────────────────

    pub fn load_memory(&self, params: MemoryParams) -> AssetResult<MemoryResult> {
        let file_name = self.memory_file_name(&params.agent_id);
        let file_path = self.user_memory_dir().join(file_name);
        match std::fs::read_to_string(&file_path) {
            Ok(content) => Ok(MemoryResult {
                memory: Some(Memory {
                    content,
                    enabled: true,
                }),
            }),
            Err(_) => Ok(MemoryResult { memory: None }),
        }
    }

    pub fn save_memory(&self, params: SaveMemoryParams) -> AssetResult<()> {
        let memory_dir = self.user_memory_dir();
        ensure_dir(&memory_dir)?;
        let file_path = memory_dir.join(self.memory_file_name(&params.agent_id));
        write_text_atomic(&file_path, &params.content)
    }

    pub fn clear_memory(&self, params: MemoryParams) -> AssetResult<()> {
        let memory_dir = self.user_memory_dir();
        if !memory_dir.is_dir() {
            return Ok(());
        }
        let file_path = memory_dir.join(self.memory_file_name(&params.agent_id));
        let _ = write_text_atomic(&file_path, "");
        Ok(())
    }

    pub fn get_user_memory_directory(&self) -> AssetResult<MemoryDirectoryResult> {
        let memory_dir = self.user_memory_dir();
        let _ = std::fs::create_dir_all(&memory_dir);
        Ok(MemoryDirectoryResult {
            path: path_to_string(&memory_dir),
        })
    }

    pub fn list_project_memories(&self) -> AssetResult<Vec<ProjectMemoryWorkspaceSummary>> {
        let projects_root = self.project_memories_root();
        match require_plain_directory(&projects_root) {
            Ok(()) => {}
            Err(error) if is_not_found_error(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
        let project_entries = match std::fs::read_dir(&projects_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(from_io(error, "scandir", &projects_root)),
        };
        let mut workspace_entries: Vec<_> = project_entries.flatten().collect();
        workspace_entries.sort_by_key(|entry| entry.file_name());

        let mut workspaces: Vec<ProjectMemoryWorkspaceSummary> = Vec::new();
        for project_entry in workspace_entries {
            let Ok(file_type) = project_entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() || file_type.is_symlink() {
                continue;
            }
            let workspace_id = project_entry.file_name().to_string_lossy().into_owned();
            let workspace_root = projects_root.join(&workspace_id);
            let memory_root = workspace_root.join(PROJECT_MEMORY_DIRECTORY_NAME);
            if !is_plain_directory(&workspace_root)? || !is_plain_directory(&memory_root)? {
                continue;
            }
            let memory_entries = match std::fs::read_dir(&memory_root) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(from_io(error, "scandir", &memory_root)),
            };
            let mut entries: Vec<_> = memory_entries.flatten().collect();
            entries.sort_by_key(|entry| entry.file_name());
            let mut files: Vec<ProjectMemoryFileSummary> = Vec::new();
            for memory_entry in entries {
                let Ok(file_type) = memory_entry.file_type() else {
                    continue;
                };
                if !file_type.is_file() || file_type.is_symlink() {
                    continue;
                }
                let name = memory_entry.file_name().to_string_lossy().into_owned();
                if !is_project_memory_file_name(&name) {
                    continue;
                }
                let file_path = memory_root.join(&name);
                let metadata = match std::fs::symlink_metadata(&file_path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(from_io(error, "lstat", &file_path)),
                };
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    continue;
                }
                files.push(ProjectMemoryFileSummary {
                    name: name.clone(),
                    path: path_to_string(&file_path),
                    kind: if name == PROJECT_MEMORY_INDEX_FILE_NAME {
                        "index".to_owned()
                    } else {
                        "item".to_owned()
                    },
                    size: metadata.len() as f64,
                    updated_at: mtime_ms(&metadata),
                });
            }
            if files.is_empty() {
                continue;
            }
            files.sort_by(|left, right| {
                if left.kind != right.kind {
                    if left.kind == "index" {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    }
                } else {
                    locale_compare(&left.name, &right.name)
                }
            });
            let updated_at = files
                .iter()
                .map(|file| file.updated_at)
                .fold(f64::NEG_INFINITY, f64::max);
            workspaces.push(ProjectMemoryWorkspaceSummary {
                label: resolve_workspace_label(&workspace_id),
                id: workspace_id,
                updated_at,
                files,
            });
        }
        workspaces.sort_by(|left, right| {
            right
                .updated_at
                .partial_cmp(&left.updated_at)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| locale_compare(&left.id, &right.id))
        });
        Ok(workspaces)
    }

    pub fn read_project_memory_file(
        &self,
        params: ReadProjectMemoryParams,
    ) -> AssetResult<ProjectMemoryFileResult> {
        if !is_valid_path_segment(&params.workspace_id)
            || !is_valid_path_segment(&params.file_name)
            || !is_project_memory_file_name(&params.file_name)
        {
            return Err(plain_error("Invalid Project Memory path"));
        }
        let projects_root = self.project_memories_root();
        require_plain_directory(&projects_root)?;
        let workspace_root = projects_root.join(&params.workspace_id);
        let memory_root = workspace_root.join(PROJECT_MEMORY_DIRECTORY_NAME);
        require_plain_directory(&workspace_root)?;
        require_plain_directory(&memory_root)?;
        let file_path = require_exact_project_memory_file(&memory_root, &params.file_name)?;

        let validate_path = || -> AssetResult<()> {
            require_plain_directory(&projects_root)?;
            require_plain_directory(&workspace_root)?;
            require_plain_directory(&memory_root)?;
            require_exact_project_memory_file(&memory_root, &params.file_name)?;
            let canonical_root = canonicalize_path(&projects_root)
                .map_err(|error| from_io(error, "realpath", &projects_root))?;
            let canonical_target = canonicalize_path(&file_path)
                .map_err(|error| from_io(error, "realpath", &file_path))?;
            if !path_is_inside(&canonical_root, &canonical_target) {
                return Err(plain_error(format!(
                    "Project Memory path is outside the local profile: {}",
                    path_to_string(&file_path)
                )));
            }
            Ok(())
        };

        read_project_memory_file_from_stable_handle(&params.file_name, &file_path, validate_path)
    }
}

// ── Project memory helpers ──────────────────────────────────────────────────

fn mtime_ms(metadata: &std::fs::Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn is_not_found_error(error: &Error) -> bool {
    error
        .as_rpc()
        .and_then(|rpc| rpc.code.as_ref())
        .and_then(|code| code.as_str())
        == Some("ENOENT")
}

fn is_valid_path_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && Path::new(value)
            .file_name()
            .is_some_and(|name| name == std::ffi::OsStr::new(value))
}

fn is_project_memory_file_name(file_name: &str) -> bool {
    file_name == PROJECT_MEMORY_INDEX_FILE_NAME
        || (file_name.ends_with(".md") && file_name != PROJECT_MEMORY_INDEX_FILE_NAME)
}

fn resolve_workspace_label(workspace_id: &str) -> String {
    let bytes = workspace_id.as_bytes();
    if bytes.len() > 17 && workspace_id.as_bytes()[workspace_id.len() - 17] == b'-' {
        let suffix = &workspace_id[workspace_id.len() - 16..];
        if suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            let slug = workspace_id[..workspace_id.len() - 17].trim();
            if !slug.is_empty() {
                return slug.to_owned();
            }
        }
    }
    workspace_id.to_owned()
}

fn is_plain_directory(path: &Path) -> AssetResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir() && !metadata.file_type().is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(from_io(error, "lstat", path)),
    }
}

fn require_plain_directory(path: &Path) -> AssetResult<()> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| from_io(error, "lstat", path))?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        Ok(())
    } else {
        Err(plain_error(format!(
            "Project Memory directory is not a regular directory: {}",
            path_to_string(path)
        )))
    }
}

fn require_exact_project_memory_file(memory_root: &Path, file_name: &str) -> AssetResult<PathBuf> {
    let entries =
        std::fs::read_dir(memory_root).map_err(|error| from_io(error, "scandir", memory_root))?;
    let requested_path = memory_root.join(file_name);
    let mut exact_entry = None;
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == file_name {
            exact_entry = Some(entry);
            break;
        }
    }
    let Some(entry) = exact_entry else {
        match std::fs::symlink_metadata(&requested_path) {
            Ok(_) => {
                return Err(plain_error(format!(
                    "Project Memory file name does not match exactly: {file_name}"
                )))
            }
            Err(error) => return Err(from_io(error, "lstat", &requested_path)),
        }
    };
    let file_type = entry
        .file_type()
        .map_err(|error| from_io(error, "lstat", &requested_path))?;
    if !file_type.is_file() || file_type.is_symlink() {
        return Err(plain_error(format!(
            "Project Memory file is not a regular file: {file_name}"
        )));
    }
    Ok(requested_path)
}

struct FileSnapshot {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileSnapshot {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            dev: {
                use std::os::unix::fs::MetadataExt;
                metadata.dev()
            },
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt;
                metadata.ino()
            },
        }
    }

    fn same(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            self.len == other.len
                && self.modified == other.modified
                && self.dev == other.dev
                && self.ino == other.ino
        }
        #[cfg(not(unix))]
        {
            self.len == other.len && self.modified == other.modified
        }
    }
}

fn read_project_memory_file_from_stable_handle(
    file_name: &str,
    file_path: &Path,
    validate_path: impl Fn() -> AssetResult<()>,
) -> AssetResult<ProjectMemoryFileResult> {
    let pre_metadata =
        std::fs::symlink_metadata(file_path).map_err(|error| from_io(error, "lstat", file_path))?;
    if !pre_metadata.is_file() || pre_metadata.file_type().is_symlink() {
        return Err(plain_error(format!(
            "Project Memory file is not a regular file: {}",
            path_to_string(file_path)
        )));
    }
    let pre_snapshot = FileSnapshot::from_metadata(&pre_metadata);
    let mut file =
        std::fs::File::open(file_path).map_err(|error| from_io(error, "open", file_path))?;
    let opened_metadata = file
        .metadata()
        .map_err(|error| from_io(error, "fstat", file_path))?;
    validate_path()?;
    let post_metadata =
        std::fs::symlink_metadata(file_path).map_err(|error| from_io(error, "lstat", file_path))?;
    let opened_snapshot = FileSnapshot::from_metadata(&opened_metadata);
    let post_snapshot = FileSnapshot::from_metadata(&post_metadata);
    if !opened_metadata.is_file()
        || !post_metadata.is_file()
        || post_metadata.file_type().is_symlink()
        || !opened_snapshot.same(&pre_snapshot)
        || !opened_snapshot.same(&post_snapshot)
    {
        return Err(throw_file_changed_error(file_name));
    }
    if opened_metadata.len() > PROJECT_MEMORY_PREVIEW_MAX_BYTES as u64 {
        return Err(throw_preview_limit_error(file_name));
    }
    let mut buffer = Vec::new();
    file.by_ref()
        .take((PROJECT_MEMORY_PREVIEW_MAX_BYTES + 1) as u64)
        .read_to_end(&mut buffer)
        .map_err(|error| from_io(error, "read", file_path))?;
    let final_metadata = file
        .metadata()
        .map_err(|error| from_io(error, "fstat", file_path))?;
    let final_snapshot = FileSnapshot::from_metadata(&final_metadata);
    if !opened_snapshot.same(&final_snapshot) {
        return Err(throw_file_changed_error(file_name));
    }
    if buffer.len() > PROJECT_MEMORY_PREVIEW_MAX_BYTES
        || final_metadata.len() > PROJECT_MEMORY_PREVIEW_MAX_BYTES as u64
    {
        return Err(throw_preview_limit_error(file_name));
    }
    Ok(ProjectMemoryFileResult {
        content: String::from_utf8_lossy(&buffer).into_owned(),
        updated_at: mtime_ms(&final_metadata),
    })
}

fn throw_preview_limit_error(file_name: &str) -> Error {
    coded_error(
        PROJECT_MEMORY_PREVIEW_LIMIT_EXCEEDED_ERROR_CODE,
        format!("Project Memory file exceeds the 5 MiB preview limit: {file_name}"),
    )
}

fn throw_file_changed_error(file_name: &str) -> Error {
    coded_error(
        PROJECT_MEMORY_FILE_CHANGED_ERROR_CODE,
        format!("Project Memory file changed during preview: {file_name}"),
    )
}

// ── Parameter parsing ───────────────────────────────────────────────────────

fn parse_memory_params(args: &[&witcode_rpc::Value], method: &str) -> AssetResult<MemoryParams> {
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let workspace_path = match json.get("workspacePath") {
        Some(Json::String(text)) => Some(text.clone()),
        None | Some(Json::Null) => None,
        Some(_) => {
            return Err(invalid_params(
                method,
                "field 'workspacePath' must be a string",
            ))
        }
    };
    let agent_id = match json.get("agentId") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => return Err(invalid_params(method, "field 'agentId' must be a string")),
        None => return Err(invalid_params(method, "missing required field 'agentId'")),
    };
    Ok(MemoryParams {
        workspace_path,
        agent_id,
    })
}

fn parse_save_memory_params(args: &[&witcode_rpc::Value]) -> AssetResult<SaveMemoryParams> {
    let method = "saveMemory";
    let base = parse_memory_params(args, method)?;
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    let config = json
        .get("config")
        .ok_or_else(|| invalid_params(method, "missing required field 'config'"))?;
    if !config.is_object() {
        return Err(invalid_params(method, "config must be an object"));
    }
    let content = match config.get("content") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => return Err(invalid_params(method, "field 'content' must be a string")),
        None => return Err(invalid_params(method, "missing required field 'content'")),
    };
    if let Some(enabled) = config.get("enabled") {
        if !enabled.is_null() && !enabled.is_boolean() {
            return Err(invalid_params(method, "field 'enabled' must be a boolean"));
        }
    }
    Ok(SaveMemoryParams {
        workspace_path: base.workspace_path,
        agent_id: base.agent_id,
        content,
    })
}

fn parse_read_project_memory_params(
    args: &[&witcode_rpc::Value],
) -> AssetResult<ReadProjectMemoryParams> {
    let method = "readProjectMemoryFile";
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let workspace_id = match json.get("workspaceId") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => {
            return Err(invalid_params(
                method,
                "field 'workspaceId' must be a string",
            ))
        }
        None => {
            return Err(invalid_params(
                method,
                "missing required field 'workspaceId'",
            ))
        }
    };
    let file_name = match json.get("fileName") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => return Err(invalid_params(method, "field 'fileName' must be a string")),
        None => return Err(invalid_params(method, "missing required field 'fileName'")),
    };
    Ok(ReadProjectMemoryParams {
        workspace_id,
        file_name,
    })
}
