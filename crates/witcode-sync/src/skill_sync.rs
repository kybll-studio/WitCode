//! `skill-sync` service (upstream `skill-sync/*`, `data-sync/skillDataSync.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Number, Value as Json};
use uuid::Uuid;
use witcode_rpc::{Error, Value};
use witcode_storage::paths::WitcodePaths;

use crate::archive::{
    create_archive, extract_archive, ArchiveEntry, ArchiveKind, ExtractError, ExtractOptions,
};
use crate::contract::{
    import_results_value, parse_import_items, parse_keys, DataSyncImportItem,
    DataSyncImportResultItem,
};
use crate::directory_content::{
    has_symlink_within, hash_directory_content, scan_directory_content,
};
use crate::error::{plain_error, SyncResult};
use crate::layout::{
    home_dir, required_string_field, user_agents_skill_root, user_witcode_cli_config_path,
    user_witcode_skill_root,
};
use crate::text::{extract_skill_frontmatter, parse_yaml_object};
use crate::util::{
    args_from_value, is_path_within, json_to_bytes, json_to_value, locale_compare, lstat_exists,
    method_not_found, path_to_string, posix_basename, realpath_simplified, relative_path_string,
    remove_dir_all_if_exists, required_object, resolve_sync_path_within, to_wire,
    update_json_object_file_result,
};
use crate::write_access::check_remote_sync_directories_write_access;

const SKILL_FILE_NAME: &str = "SKILL.md";
const SKILL_META_FILE_NAME: &str = "_meta.json";
const SKILL_SYNC_SIZE_LIMIT_ERROR_CODE: &str = "SKILL_SYNC_SIZE_LIMIT_EXCEEDED";
pub const SKILL_DATA_SYNC_MAX_ITEM_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_SKILL_SCAN_DEPTH: usize = 8;
const SKILL_SCAN_EXCLUDED_DIRECTORY_NAMES: &[&str] = &[
    "node_modules",
    "dist",
    "build",
    "out",
    "target",
    "vendor",
    "coverage",
    ".cache",
    ".next",
    ".turbo",
    ".venv",
    "__pycache__",
];
const SKILL_DISCOVERY_DOT_DIR_ALLOWLIST: &[&str] = &[".system"];
const UNSAFE_SKILL_PATH_LABEL: &str = "unsafe skill sync path";

#[derive(Clone)]
pub struct SkillSyncOptions {
    pub paths: WitcodePaths,
    /// Defaults to [`SKILL_DATA_SYNC_MAX_ITEM_BYTES`] (20 MiB).
    pub max_item_bytes: Option<usize>,
}

impl SkillSyncOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            max_item_bytes: None,
        }
    }
}

/// Service backing the `skill-sync` channel.
#[derive(Clone)]
pub struct SkillSyncService {
    paths: WitcodePaths,
    max_item_bytes: usize,
}

impl SkillSyncService {
    pub fn new(paths: WitcodePaths) -> Self {
        Self::with_options(SkillSyncOptions::new(paths))
    }

    pub fn with_options(options: SkillSyncOptions) -> Self {
        Self {
            paths: options.paths,
            max_item_bytes: options
                .max_item_bytes
                .unwrap_or(SKILL_DATA_SYNC_MAX_ITEM_BYTES),
        }
    }

    pub fn paths(&self) -> &WitcodePaths {
        &self.paths
    }

    pub fn max_item_bytes(&self) -> usize {
        self.max_item_bytes
    }

    fn home(&self) -> PathBuf {
        home_dir(&self.paths)
    }

    pub async fn dispatch(&self, command: &str, arg: &Value) -> Result<Value, Error> {
        let args = args_from_value(arg);
        match command {
            "checkSyncWriteAccess" => self.check_sync_write_access(),
            "exportSyncItems" => self.export_sync_items(&args),
            "getSyncContentHashes" => self.get_sync_content_hashes(&args),
            "importSyncItems" => self.import_sync_items(&args),
            "listSyncItems" => self.list_sync_items(),
            other => Err(method_not_found(other)),
        }
    }

    fn list_sync_items(&self) -> SyncResult<Value> {
        let home = self.home();
        let index = resolve_user_skills(&home)?;
        let overrides = read_skill_enabled_overrides(&home);
        let mut items = Vec::with_capacity(index.list.len());
        for (position, skill) in index.list.iter().enumerate() {
            let parent = find_parent_skill(&index.list, position);
            items.push(list_item(
                skill,
                &overrides,
                parent.map(|parent| parent.key.as_str()),
                self.max_item_bytes,
            )?);
        }
        let mut result = Map::new();
        result.insert("items".to_owned(), Json::Array(items));
        result.insert("homeDir".to_owned(), Json::String(path_to_string(&home)));
        Ok(json_to_value(Json::Object(result)))
    }

    fn get_sync_content_hashes(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let keys = parse_keys(&params)?;
        let home = self.home();
        let index = resolve_user_skills(&home)?;
        let mut hashes = Map::new();
        for key in keys {
            let Some(skill) = index.get(&key) else {
                continue;
            };
            if let Some(hash) = hash_skill(skill, self.max_item_bytes)? {
                hashes.insert(key, Json::String(hash));
            }
        }
        let mut result = Map::new();
        result.insert("hashes".to_owned(), Json::Object(hashes));
        Ok(json_to_value(Json::Object(result)))
    }

    fn check_sync_write_access(&self) -> SyncResult<Value> {
        let home = self.home();
        let config_path = user_witcode_cli_config_path(&home);
        let config_dir = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.clone());
        let result = check_remote_sync_directories_write_access(&[
            user_witcode_skill_root(&home),
            config_dir,
        ]);
        to_wire(&result)
    }

    fn export_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let keys = parse_keys(&params)?;
        let home = self.home();
        let index = resolve_user_skills(&home)?;
        let overrides = read_skill_enabled_overrides(&home);
        let mut selected: Vec<usize> = Vec::with_capacity(keys.len());
        for key in &keys {
            let Some(position) = index.position(key) else {
                return Err(plain_error(format!("skill sync item not found: {key}")));
            };
            selected.push(position);
        }
        let packed: Vec<usize> = selected
            .iter()
            .enumerate()
            .filter(|(_, skill_position)| {
                !selected.iter().any(|other_position| {
                    other_position != *skill_position
                        && is_path_within(
                            Path::new(&index.list[*other_position].directory_path),
                            Path::new(&index.list[**skill_position].directory_path),
                        )
                })
            })
            .map(|(_, position)| *position)
            .collect();
        let mut entries: Vec<ArchiveEntry> = Vec::with_capacity(packed.len());
        for position in &packed {
            let skill = &index.list[*position];
            let source_path = realpath_simplified(Path::new(&skill.directory_path))
                .map_err(|error| plain_error(error.to_string()))?;
            let scan = scan_directory_content(&source_path, &[])?;
            if scan.total_bytes > self.max_item_bytes as u64 {
                return Err(skill_size_limit_error(
                    scan.total_bytes as usize,
                    self.max_item_bytes,
                    "selected-content",
                ));
            }
            entries.push(ArchiveEntry::source(
                source_path,
                skill.directory_name.clone(),
            ));
        }
        let archive = create_archive(&entries, ArchiveKind::Skill).map_err(plain_error)?;
        if archive.len() > self.max_item_bytes {
            return Err(skill_size_limit_error(
                archive.len(),
                self.max_item_bytes,
                "archive",
            ));
        }
        let mut item_values = Vec::with_capacity(selected.len());
        for position in &selected {
            let skill = &index.list[*position];
            let mut item = Map::new();
            item.insert("key".to_owned(), Json::String(skill.key.clone()));
            item.insert("name".to_owned(), Json::String(skill.name.clone()));
            item.insert(
                "directoryName".to_owned(),
                Json::String(skill.directory_name.clone()),
            );
            item.insert(
                "enabled".to_owned(),
                Json::Bool(is_skill_enabled(
                    &overrides,
                    Path::new(&skill.skill_file_path),
                )),
            );
            item_values.push(json_to_value(Json::Object(item)));
        }
        Ok(Value::Object(vec![
            ("archive".to_owned(), Value::Buffer(archive)),
            (
                "sourceHomeDir".to_owned(),
                Value::String(path_to_string(&home)),
            ),
            ("items".to_owned(), Value::Array(item_values)),
        ]))
    }

    fn import_sync_items(&self, args: &[&Value]) -> SyncResult<Value> {
        let params = required_object(args, 0, "params")?;
        let items = parse_import_items(&params)?;
        let payload = match params.get("payload") {
            Some(Json::Object(map)) => map.clone(),
            Some(other) => {
                return Err(plain_error(format!(
                    "payload must be an object (got {})",
                    crate::util::json_type_name(other)
                )))
            }
            None => return Err(plain_error("Missing payload")),
        };
        let archive = match payload.get("archive") {
            None | Some(Json::Null) => return Err(plain_error("Missing payload.archive")),
            Some(value) => json_to_bytes(value)?,
        };
        if archive.len() > self.max_item_bytes {
            return Err(skill_size_limit_error(
                archive.len(),
                self.max_item_bytes,
                "archive",
            ));
        }
        let payload_items = parse_payload_items(&payload)?;
        let payload_by_key: HashMap<String, PayloadSkillItem> = payload_items
            .into_iter()
            .map(|item| (item.key.clone(), item))
            .collect();
        let home = self.home();
        let target_root = user_witcode_skill_root(&home);
        std::fs::create_dir_all(&target_root).map_err(|error| plain_error(error.to_string()))?;
        let temp_root = target_root.join(format!(".sync-tmp-{}", Uuid::new_v4()));
        let incoming_root = temp_root.join("incoming");
        let mut keep_temp_root = false;
        let outcome = (|| -> SyncResult<Value> {
            extract_archive(
                &archive,
                &incoming_root,
                ArchiveKind::Skill,
                &ExtractOptions {
                    max_extracted_bytes: Some(self.max_item_bytes),
                },
            )
            .map_err(map_extract_error)?;
            let current = resolve_user_skills(&home)?;
            let mut results: Vec<Option<ImportResultWithPath>> =
                (0..items.len()).map(|_| None).collect();
            let mut ordered: Vec<usize> = (0..items.len()).collect();
            ordered.sort_by_key(|index| {
                payload_by_key
                    .get(&items[*index].key)
                    .map(|item| directory_depth(Some(&item.directory_name)))
                    .unwrap_or(0)
            });
            let mut placed: Vec<PlacedSkill> = Vec::new();
            for index in ordered {
                let item = &items[index];
                let payload_item = payload_by_key.get(&item.key);
                let placed_ancestor = payload_item
                    .and_then(|item| find_placed_ancestor(&placed, &item.directory_name));
                let result = import_one(
                    item,
                    payload_item,
                    &incoming_root,
                    &temp_root,
                    &target_root,
                    &current,
                    placed_ancestor,
                    index,
                    &mut keep_temp_root,
                )?;
                let placed_path = match result.item.status {
                    "created" => result.created_path.clone(),
                    "updated" => current
                        .get(&item.key)
                        .map(|skill| skill.directory_path.clone()),
                    _ => None,
                };
                if let (Some(payload_item), Some(path)) = (payload_item, placed_path) {
                    placed.push(PlacedSkill {
                        directory_name: payload_item.directory_name.clone(),
                        path,
                    });
                }
                results[index] = Some(result);
            }
            apply_created_enabled_state(&mut results, &payload_by_key, &home);
            let final_results: Vec<DataSyncImportResultItem> = results
                .into_iter()
                .flatten()
                .map(|result| result.item)
                .collect();
            Ok(import_results_value(&final_results))
        })();
        if !keep_temp_root {
            let _ = std::fs::remove_dir_all(&temp_root);
        }
        outcome
    }
}

pub fn skill_size_limit_error(actual_bytes: usize, max_bytes: usize, phase: &str) -> Error {
    let data = serde_json::json!({
        "actualBytes": actual_bytes,
        "maxBytes": max_bytes,
        "phase": phase,
    });
    Error::named(
        "SkillSyncSizeLimitError",
        format!("skill sync size limit exceeded: {actual_bytes}/{max_bytes} ({phase})"),
    )
    .with_code(SKILL_SYNC_SIZE_LIMIT_ERROR_CODE)
    .with_data(json_to_value(data))
}

fn map_extract_error(error: ExtractError) -> Error {
    match error {
        ExtractError::SkillSizeLimit {
            actual_bytes,
            max_bytes,
            phase,
        } => skill_size_limit_error(actual_bytes, max_bytes, phase),
        ExtractError::PluginLimit(message) | ExtractError::Invalid(message) => plain_error(message),
    }
}

#[derive(Clone)]
struct PayloadSkillItem {
    key: String,
    directory_name: String,
    enabled: bool,
}

fn parse_payload_items(payload: &Map<String, Json>) -> SyncResult<Vec<PayloadSkillItem>> {
    let Some(Json::Array(items)) = payload.get("items") else {
        return match payload.get("items") {
            Some(other) => Err(plain_error(format!(
                "payload.items must be an array (got {})",
                crate::util::json_type_name(other)
            ))),
            None => Err(plain_error("Missing payload.items")),
        };
    };
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Json::Object(object) = item else {
            return Err(plain_error(format!(
                "payload.items must contain objects (got {})",
                crate::util::json_type_name(item)
            )));
        };
        let key = required_string_field(object, "key")?;
        let directory_name = required_string_field(object, "directoryName")?;
        let enabled = !matches!(object.get("enabled"), Some(Json::Bool(false)));
        parsed.push(PayloadSkillItem {
            key,
            directory_name,
            enabled,
        });
    }
    Ok(parsed)
}

#[derive(Clone)]
struct UserSkillCandidate {
    name: String,
    directory_name: String,
    description: String,
    path: PathBuf,
}

#[derive(Clone)]
struct ResolvedUserSkill {
    key: String,
    name: String,
    description: String,
    directory_name: String,
    directory_path: String,
    skill_file_path: String,
    location: &'static str,
    is_symlink: bool,
}

struct SkillIndex {
    list: Vec<ResolvedUserSkill>,
    index: HashMap<String, usize>,
}

impl SkillIndex {
    fn get(&self, key: &str) -> Option<&ResolvedUserSkill> {
        self.index
            .get(key)
            .and_then(|position| self.list.get(*position))
    }

    fn position(&self, key: &str) -> Option<usize> {
        self.index.get(key).copied()
    }
}

pub const fn skill_data_sync_max_item_bytes() -> usize {
    SKILL_DATA_SYNC_MAX_ITEM_BYTES
}

pub fn should_walk_skill_directory_entry(entry_name: &str) -> bool {
    if SKILL_SCAN_EXCLUDED_DIRECTORY_NAMES.contains(&entry_name) {
        return false;
    }
    if !entry_name.starts_with('.') {
        return true;
    }
    SKILL_DISCOVERY_DOT_DIR_ALLOWLIST.contains(&entry_name)
}

/// Bounded depth-first walk yielding every `SKILL.md` path under `root_path`.
pub fn walk_skill_markdown_paths(root_path: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root_path.to_path_buf(), 0)];
    let mut visited_symlinks: HashSet<PathBuf> = HashSet::new();
    while let Some((dir, depth)) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        let mut has_skill_file = false;
        let mut child_directories: Vec<PathBuf> = Vec::new();
        let mut child_symlinks: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if name == SKILL_FILE_NAME && !file_type.is_dir() {
                has_skill_file = true;
                continue;
            }
            if !should_walk_skill_directory_entry(&name) {
                continue;
            }
            let entry_path = entry.path();
            if file_type.is_dir() {
                child_directories.push(entry_path);
            } else if file_type.is_symlink() {
                child_symlinks.push(entry_path);
            }
        }
        if has_skill_file {
            result.push(dir.join(SKILL_FILE_NAME));
        }
        if depth >= MAX_SKILL_SCAN_DEPTH {
            continue;
        }
        for child_directory in child_directories {
            stack.push((child_directory, depth + 1));
        }
        for child_symlink in child_symlinks {
            let Ok(target_stat) = std::fs::metadata(&child_symlink) else {
                continue;
            };
            if !target_stat.is_dir() {
                continue;
            }
            let canonical =
                realpath_simplified(&child_symlink).unwrap_or_else(|_| child_symlink.clone());
            if !visited_symlinks.insert(canonical) {
                continue;
            }
            stack.push((child_symlink, depth + 1));
        }
    }
    result
}

pub fn normalize_skill_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

pub fn read_skill_file_or_null(skill_path: &Path) -> SyncResult<Option<String>> {
    match std::fs::read_to_string(skill_path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(plain_error(error.to_string())),
    }
}

pub fn parse_skill_metadata(content: &str, fallback_name: &str) -> (String, String) {
    let fallback = (fallback_name.to_owned(), String::new());
    let Some(frontmatter) = extract_skill_frontmatter(content) else {
        return fallback;
    };
    let Ok(metadata) = parse_yaml_object(&frontmatter) else {
        return fallback;
    };
    let name = match metadata.get("name") {
        Some(Json::String(text)) if !text.trim().is_empty() => text.trim().to_owned(),
        _ => fallback_name.to_owned(),
    };
    let description = match metadata.get("description") {
        Some(Json::String(text)) => text.trim().to_owned(),
        _ => String::new(),
    };
    (name, description)
}

fn collect_user_skill_candidates(home: &Path) -> SyncResult<Vec<UserSkillCandidate>> {
    let witcode_root = user_witcode_skill_root(home);
    let raw_witcode = collect_user_skill_candidates_in_root(&witcode_root)?;
    let covered = collect_covered_skill_directory_names_in_root(&witcode_root)?;
    let witcode_name_keys: HashSet<String> = raw_witcode
        .iter()
        .map(|candidate| normalize_skill_name_key(&candidate.name))
        .collect();
    let mut seen_realpaths: HashSet<PathBuf> = HashSet::new();
    let mut witcode_candidates = dedupe_candidates(raw_witcode, &mut seen_realpaths);
    let agents_root = user_agents_skill_root(home);
    let agents_raw: Vec<UserSkillCandidate> = collect_user_skill_candidates_in_root(&agents_root)?
        .into_iter()
        .filter(|candidate| {
            !covered.contains(&candidate.directory_name)
                && !witcode_name_keys.contains(&normalize_skill_name_key(&candidate.name))
        })
        .collect();
    let agents_candidates = dedupe_candidates(agents_raw, &mut seen_realpaths);
    witcode_candidates.extend(agents_candidates);
    witcode_candidates
        .sort_by(|left, right| locale_compare(&left.directory_name, &right.directory_name));
    Ok(witcode_candidates)
}

fn collect_user_skill_candidates_in_root(root: &Path) -> SyncResult<Vec<UserSkillCandidate>> {
    if !crate::util::exists_sync(root) {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    for skill_path in walk_skill_markdown_paths(root) {
        let Some(directory_path) = skill_path.parent() else {
            continue;
        };
        let relative = relative_path_string(root, directory_path);
        if relative.is_empty() {
            continue;
        }
        let content = read_skill_file_or_null(&skill_path)?;
        if let Some(content) = content {
            let (name, description) = parse_skill_metadata(&content, &posix_basename(&relative));
            candidates.push(UserSkillCandidate {
                name,
                directory_name: relative,
                description,
                path: skill_path,
            });
        }
    }
    candidates.sort_by(|left, right| locale_compare(&left.directory_name, &right.directory_name));
    Ok(candidates)
}

fn collect_covered_skill_directory_names_in_root(root: &Path) -> SyncResult<HashSet<String>> {
    let mut directory_names = HashSet::new();
    if !crate::util::exists_sync(root) {
        return Ok(directory_names);
    }
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];
    while let Some((directory_path, relative_path, depth)) = stack.pop() {
        let skill_file_path = directory_path.join(SKILL_FILE_NAME);
        if !relative_path.is_empty() && read_skill_file_or_null(&skill_file_path)?.is_some() {
            directory_names.insert(relative_path.clone());
        }
        if depth >= MAX_SKILL_SCAN_DEPTH {
            continue;
        }
        let entries = match std::fs::read_dir(&directory_path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(plain_error(error.to_string())),
        };
        for entry in entries {
            let entry = entry.map_err(|error| plain_error(error.to_string()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !should_walk_skill_directory_entry(&name) {
                continue;
            }
            let entry_path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            let is_directory = file_type.is_dir()
                || (file_type.is_symlink()
                    && std::fs::metadata(&entry_path)
                        .map(|metadata| metadata.is_dir())
                        .unwrap_or(false));
            if !is_directory {
                continue;
            }
            let next_relative = if relative_path.is_empty() {
                name
            } else {
                format!("{relative_path}/{name}")
            };
            stack.push((entry_path, next_relative, depth + 1));
        }
    }
    Ok(directory_names)
}

fn dedupe_candidates(
    candidates: Vec<UserSkillCandidate>,
    seen_realpaths: &mut HashSet<PathBuf>,
) -> Vec<UserSkillCandidate> {
    let mut result = Vec::new();
    for candidate in candidates {
        let canonical =
            realpath_simplified(&candidate.path).unwrap_or_else(|_| candidate.path.clone());
        if !seen_realpaths.insert(canonical) {
            continue;
        }
        result.push(candidate);
    }
    result
}

fn resolve_user_skills(home: &Path) -> SyncResult<SkillIndex> {
    let witcode_root = user_witcode_skill_root(home);
    let mut list: Vec<ResolvedUserSkill> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for candidate in collect_user_skill_candidates(home)? {
        let key = normalize_skill_name_key(&candidate.name);
        if index.contains_key(&key) {
            continue;
        }
        let directory_path = candidate
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let location = if is_path_within(&witcode_root, &directory_path) {
            "witcode"
        } else {
            "agents"
        };
        let is_symlink = if location == "witcode" {
            has_symlink_within(&witcode_root, &directory_path)?
        } else {
            false
        };
        let position = list.len();
        index.insert(key.clone(), position);
        list.push(ResolvedUserSkill {
            key,
            name: candidate.name,
            description: candidate.description,
            directory_name: candidate.directory_name,
            directory_path: path_to_string(&directory_path),
            skill_file_path: path_to_string(&candidate.path),
            location,
            is_symlink,
        });
    }
    Ok(SkillIndex { list, index })
}

fn read_skill_enabled_overrides(home: &Path) -> Map<String, Json> {
    let config_path = user_witcode_cli_config_path(home);
    let Ok(raw) = std::fs::read_to_string(config_path) else {
        return Map::new();
    };
    let Ok(Json::Object(parsed)) = serde_json::from_str::<Json>(&raw) else {
        return Map::new();
    };
    match parsed.get("skills") {
        Some(Json::Object(skills)) => skills.clone(),
        _ => Map::new(),
    }
}

fn normalize_skill_config_path(path: &str) -> String {
    path.replace('\\', "/")
}

fn is_skill_enabled(overrides: &Map<String, Json>, skill_file_path: &Path) -> bool {
    let key = normalize_skill_config_path(&path_to_string(skill_file_path));
    match overrides.get(&key) {
        Some(Json::Object(map)) => !matches!(map.get("enable"), Some(Json::Bool(false))),
        _ => true,
    }
}

fn read_skill_store_version(directory_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(directory_path.join(SKILL_META_FILE_NAME)).ok()?;
    let parsed: Json = serde_json::from_str(&raw).ok()?;
    let Json::Object(object) = parsed else {
        return None;
    };
    let version = object.get("version").and_then(Json::as_str)?;
    let trimmed = version.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn find_parent_skill(skills: &[ResolvedUserSkill], position: usize) -> Option<&ResolvedUserSkill> {
    let skill = &skills[position];
    let mut nearest: Option<&ResolvedUserSkill> = None;
    for (other_position, other) in skills.iter().enumerate() {
        if other_position == position {
            continue;
        }
        if is_path_within(
            Path::new(&other.directory_path),
            Path::new(&skill.directory_path),
        ) && nearest.is_none_or(|current| {
            is_path_within(
                Path::new(&current.directory_path),
                Path::new(&other.directory_path),
            )
        }) {
            nearest = Some(other);
        }
    }
    nearest
}

fn list_item(
    skill: &ResolvedUserSkill,
    overrides: &Map<String, Json>,
    parent_key: Option<&str>,
    max_item_bytes: usize,
) -> SyncResult<Json> {
    let content_root = realpath_simplified(Path::new(&skill.directory_path))
        .map_err(|error| plain_error(error.to_string()))?;
    let scan = scan_directory_content(&content_root, &[])?;
    let version = read_skill_store_version(&content_root);
    let mut map = Map::new();
    map.insert("key".to_owned(), Json::String(skill.key.clone()));
    map.insert("name".to_owned(), Json::String(skill.name.clone()));
    map.insert(
        "description".to_owned(),
        Json::String(skill.description.clone()),
    );
    if let Some(parent_key) = parent_key {
        map.insert("parentKey".to_owned(), Json::String(parent_key.to_owned()));
    }
    if let Some(version) = version {
        map.insert("version".to_owned(), Json::String(version));
    }
    let mut signature = Map::new();
    signature.insert(
        "fileCount".to_owned(),
        Json::Number(Number::from(scan.file_count)),
    );
    signature.insert(
        "totalBytes".to_owned(),
        Json::Number(Number::from(scan.total_bytes)),
    );
    map.insert("signature".to_owned(), Json::Object(signature));
    map.insert(
        "enabled".to_owned(),
        Json::Bool(is_skill_enabled(
            overrides,
            Path::new(&skill.skill_file_path),
        )),
    );
    if scan.total_bytes > max_item_bytes as u64 {
        map.insert(
            "exportBlockedReason".to_owned(),
            Json::String("size-limit".to_owned()),
        );
    } else if scan.contains_symlink {
        map.insert(
            "exportBlockedReason".to_owned(),
            Json::String("contains-symlink".to_owned()),
        );
    }
    if skill.location == "agents" {
        map.insert(
            "overwriteBlockedReason".to_owned(),
            Json::String("compat-directory".to_owned()),
        );
    } else if skill.is_symlink {
        map.insert(
            "overwriteBlockedReason".to_owned(),
            Json::String("target-symlink".to_owned()),
        );
    }
    Ok(Json::Object(map))
}

fn hash_skill(skill: &ResolvedUserSkill, max_item_bytes: usize) -> SyncResult<Option<String>> {
    let content_root = realpath_simplified(Path::new(&skill.directory_path))
        .map_err(|error| plain_error(error.to_string()))?;
    let scan = scan_directory_content(&content_root, &[])?;
    if scan.total_bytes > max_item_bytes as u64 {
        return Ok(None);
    }
    Ok(Some(hash_directory_content(&content_root, &[])?))
}

struct PlacedSkill {
    directory_name: String,
    path: String,
}

fn directory_depth(directory_name: Option<&str>) -> usize {
    match directory_name {
        Some(name) if !name.is_empty() => name.split('/').count(),
        _ => 0,
    }
}

fn find_placed_ancestor<'a>(
    placed: &'a [PlacedSkill],
    directory_name: &str,
) -> Option<&'a PlacedSkill> {
    let mut nearest: Option<&PlacedSkill> = None;
    for candidate in placed {
        if directory_name.starts_with(&format!("{}/", candidate.directory_name))
            && nearest
                .is_none_or(|current| candidate.directory_name.len() > current.directory_name.len())
        {
            nearest = Some(candidate);
        }
    }
    nearest
}

struct ImportResultWithPath {
    item: DataSyncImportResultItem,
    created_path: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn import_one(
    item: &DataSyncImportItem,
    payload_item: Option<&PayloadSkillItem>,
    incoming_root: &Path,
    temp_root: &Path,
    target_root: &Path,
    current: &SkillIndex,
    placed_ancestor: Option<&PlacedSkill>,
    index: usize,
    keep_temp_root: &mut bool,
) -> SyncResult<ImportResultWithPath> {
    let failed = |error: String| ImportResultWithPath {
        item: DataSyncImportResultItem::failed(item.key.clone(), error),
        created_path: None,
    };
    let Some(payload_item) = payload_item else {
        return Ok(failed("skill is missing from the sync payload".to_owned()));
    };
    let followed_path = match placed_ancestor {
        Some(ancestor) => {
            let relative = &payload_item.directory_name[ancestor.directory_name.len() + 1..];
            Some(
                resolve_sync_path_within(
                    Path::new(&ancestor.path),
                    relative,
                    UNSAFE_SKILL_PATH_LABEL,
                )
                .map_err(plain_error)?,
            )
        }
        None => None,
    };
    let extracted_path = match &followed_path {
        Some(path) => path.clone(),
        None => resolve_sync_path_within(
            incoming_root,
            &payload_item.directory_name,
            UNSAFE_SKILL_PATH_LABEL,
        )
        .map_err(plain_error)?,
    };
    let Some(content) = read_skill_file_or_null(&extracted_path.join(SKILL_FILE_NAME))? else {
        return Ok(failed("SKILL.md is missing".to_owned()));
    };
    let (name, _description) =
        parse_skill_metadata(&content, &posix_basename(&payload_item.directory_name));
    if normalize_skill_name_key(&name) != item.key {
        return Ok(failed("skill name does not match the sync key".to_owned()));
    }
    let existing = current.get(&item.key).cloned();

    if let Some(followed_path) = followed_path {
        if let Some(existing) = existing {
            return Ok(failed(format!(
                "written along with its parent skill, but the target already has this skill at {}; it was not overwritten",
                existing.directory_path
            )));
        }
        return Ok(ImportResultWithPath {
            item: DataSyncImportResultItem::simple(item.key.clone(), "created"),
            created_path: Some(path_to_string(&followed_path)),
        });
    }

    if item.is_create_only() {
        if existing.is_some() {
            return Ok(ImportResultWithPath {
                item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
                created_path: None,
            });
        }
        let target_path = resolve_sync_path_within(
            target_root,
            &payload_item.directory_name,
            UNSAFE_SKILL_PATH_LABEL,
        )
        .map_err(plain_error)?;
        let attempt = (|| -> std::io::Result<()> {
            if let Some(parent) = target_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&extracted_path, &target_path)
        })();
        return match attempt {
            Ok(()) => Ok(ImportResultWithPath {
                item: DataSyncImportResultItem::simple(item.key.clone(), "created"),
                created_path: Some(path_to_string(&target_path)),
            }),
            Err(error) => {
                if lstat_exists(&target_path) {
                    Ok(failed(format!(
                        "target path already exists: {}",
                        target_path.display()
                    )))
                } else {
                    Ok(failed(error.to_string()))
                }
            }
        };
    }

    let Some(existing) = existing else {
        return Ok(ImportResultWithPath {
            item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
            created_path: None,
        });
    };
    if existing.location != "witcode" || existing.is_symlink {
        return Ok(failed(format!(
            "target cannot be overwritten: {}",
            existing.directory_path
        )));
    }
    let nested = current.list.iter().find(|other| {
        other.key != existing.key
            && is_path_within(
                Path::new(&existing.directory_path),
                Path::new(&other.directory_path),
            )
    });
    if let Some(nested) = nested {
        return Ok(failed(format!(
            "target directory contains another skill: {}",
            nested.directory_path
        )));
    }
    let current_hash = hash_directory_content(Path::new(&existing.directory_path), &[])?;
    let expected = item.expected_target_hash.as_deref().unwrap_or_default();
    if expected.is_empty() || current_hash != expected {
        return Ok(ImportResultWithPath {
            item: DataSyncImportResultItem::simple(item.key.clone(), "conflict"),
            created_path: None,
        });
    }
    let backup_path = temp_root.join(format!("backup-{index}"));
    if let Err(error) = std::fs::rename(&existing.directory_path, &backup_path) {
        return Ok(failed(error.to_string()));
    }
    match std::fs::rename(&extracted_path, &existing.directory_path) {
        Ok(()) => Ok(ImportResultWithPath {
            item: DataSyncImportResultItem::simple(item.key.clone(), "updated"),
            created_path: None,
        }),
        Err(error) => {
            let message = error.to_string();
            match std::fs::rename(&backup_path, &existing.directory_path) {
                Ok(()) => Ok(failed(message)),
                Err(restore_error) => {
                    *keep_temp_root = true;
                    tracing::error!(
                        "技能覆盖失败且还原备份失败，已保留备份: target={}, backup={}, error={}, restoreError={}",
                        existing.directory_path,
                        backup_path.display(),
                        message,
                        restore_error
                    );
                    Ok(failed(format!(
                        "{message}; restoring the original failed, original content kept at {}",
                        backup_path.display()
                    )))
                }
            }
        }
    }
}

fn apply_created_enabled_state(
    results: &mut [Option<ImportResultWithPath>],
    payload_by_key: &HashMap<String, PayloadSkillItem>,
    home: &Path,
) {
    let overrides = read_skill_enabled_overrides(home);
    let mut entries: Vec<(usize, String, bool)> = Vec::new();
    for (index, slot) in results.iter().enumerate() {
        let Some(result) = slot else { continue };
        if result.item.status != "created" {
            continue;
        }
        let Some(created_path) = &result.created_path else {
            continue;
        };
        let skill_file_path = Path::new(created_path).join(SKILL_FILE_NAME);
        let disabled = payload_by_key
            .get(&result.item.key)
            .map(|item| !item.enabled)
            .unwrap_or(false);
        let enabled = is_skill_enabled(&overrides, &skill_file_path);
        if disabled == !enabled {
            continue;
        }
        entries.push((
            index,
            normalize_skill_config_path(&path_to_string(&skill_file_path)),
            disabled,
        ));
    }
    if entries.is_empty() {
        return;
    }
    let config_path = user_witcode_cli_config_path(home);
    let outcome = update_json_object_file_result(&config_path, |config| {
        let mut next = config.clone();
        let mut skills = config
            .get("skills")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        for (_, config_key, disabled) in &entries {
            if *disabled {
                let mut entry = Map::new();
                entry.insert("enable".to_owned(), Json::Bool(false));
                skills.insert(config_key.clone(), Json::Object(entry));
            } else {
                skills.remove(config_key);
            }
        }
        if !skills.is_empty() {
            next.insert("skills".to_owned(), Json::Object(skills));
        } else {
            next.remove("skills");
        }
        Ok(next)
    });
    if let Err(error) = outcome {
        let message = error.to_string();
        let removed: Vec<String> = entries
            .iter()
            .filter_map(|(index, _, _)| {
                results[*index]
                    .as_ref()
                    .and_then(|result| result.created_path.clone())
            })
            .collect();
        for (index, _, _) in &entries {
            if let Some(slot) = results[*index].as_mut() {
                if let Some(created_path) = &slot.created_path {
                    let _ = remove_dir_all_if_exists(Path::new(created_path));
                }
                slot.item.status = "failed";
                slot.item.error = Some(message.clone());
            }
        }
        for slot in results.iter_mut() {
            let Some(result) = slot else { continue };
            if result.item.status != "created" {
                continue;
            }
            let Some(created_path) = &result.created_path else {
                continue;
            };
            if removed.iter().any(|removed_path| {
                is_path_within(Path::new(removed_path), Path::new(created_path))
            }) {
                result.item.status = "failed";
                result.item.error = Some(message.clone());
            }
        }
    }
}
