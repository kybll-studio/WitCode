//! `skills` service (`ISkillsService`), native port of upstream
//! `packages/services/src/skills/{skillsService,skillDiscoveryWalk}.ts`.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;
use serde_json::{json, Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::paths::{WitcodePaths, DATA_ROOT_DIR_NAME};

use crate::error::{from_io, invalid_params, plain_error, AssetResult};
use crate::plugins::{
    parse_path_list, read_installed_plugin_roots, read_plugin_config, read_plugin_manifest_strict,
    resolve_config_path, resolve_inside, resolve_plugin_storage_root,
    scan_official_plugin_cache_root_paths,
};
use crate::util::{
    args_from_value, canonicalize_path, ensure_dir, hash_stable_id_part, locale_compare,
    normalize_lexical, path_exists, path_to_string, read_user_config_lossy, required_arg, to_wire,
    update_json_object_file_with, value_to_json, void_result, WITCODE_INLINE_PLUGIN_MARKETPLACE,
    WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID,
};

pub const SKILL_FILE_NAME: &str = "SKILL.md";
pub const MAX_SKILL_SCAN_DEPTH: usize = 8;
pub const MAX_DESCRIPTION_LENGTH: usize = 1024;
const SKILL_META_FILE_NAME: &str = "_meta.json";
const WITCODE_PROVIDER: &str = "glm";

const EXCLUDED_DIRECTORY_NAMES: &[&str] = &[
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

// ── Wire types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SkillMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub scope: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<SkillMetadata>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDiagnostic {
    pub code: String,
    pub severity: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillsCapability {
    pub user_scope_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_scope_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillsListResult {
    pub skills: Vec<SkillSummary>,
    pub capability: SkillsCapability,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillsPromptContext {
    pub prompt: String,
    pub activated_skill_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopySkillResult {
    pub new_path: String,
}

// ── Service options ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SkillsServiceOptions {
    pub paths: WitcodePaths,
    pub is_desktop_runtime: bool,
}

impl SkillsServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self {
            paths,
            is_desktop_runtime: true,
        }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(WitcodePaths::with_base_dir(base_dir))
    }

    pub fn with_desktop_runtime(mut self, value: bool) -> Self {
        self.is_desktop_runtime = value;
        self
    }
}

pub struct SkillsService {
    paths: WitcodePaths,
    is_desktop_runtime: bool,
    write_lock: Mutex<()>,
}

impl SkillsService {
    pub fn new(options: SkillsServiceOptions) -> Self {
        Self {
            paths: options.paths,
            is_desktop_runtime: options.is_desktop_runtime,
            write_lock: Mutex::new(()),
        }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(SkillsServiceOptions::with_base_dir(base_dir))
    }

    fn home_dir(&self) -> PathBuf {
        self.paths.agent_user_instructions_home_dir()
    }

    fn cli_config_path(&self) -> PathBuf {
        self.home_dir()
            .join(DATA_ROOT_DIR_NAME)
            .join("cli")
            .join("config.json")
    }

    fn user_witcode_skill_root(&self) -> PathBuf {
        self.home_dir().join(DATA_ROOT_DIR_NAME).join("skills")
    }

    fn user_agents_skill_root(&self) -> PathBuf {
        self.home_dir().join(".agents").join("skills")
    }

    fn workspace_witcode_skill_root(workspace_path: &str) -> PathBuf {
        PathBuf::from(workspace_path)
            .join(".witcode")
            .join("skills")
    }

    // ── RPC dispatch ────────────────────────────────────────────────────────

    pub async fn dispatch(
        &self,
        command: &str,
        arg: &witcode_rpc::Value,
    ) -> Result<witcode_rpc::Value, Error> {
        let args = args_from_value(arg);
        match command {
            "list" => {
                let params = parse_workspace_params(&args, "list")?;
                to_wire(&self.list(
                    params.workspace_path,
                    params.workspace_identity,
                    params.provider,
                )?)
            }
            "setEnabled" => {
                let params = parse_set_enabled_params(&args)?;
                self.set_enabled(params)?;
                Ok(void_result())
            }
            "buildPromptContext" => {
                let params = parse_prompt_context_params(&args)?;
                to_wire(&self.build_prompt_context(params)?)
            }
            "copyToCommon" => {
                let params = parse_skill_action_params(&args, "copyToCommon")?;
                to_wire(&self.copy_to_common(params)?)
            }
            "removeFromCommon" => {
                let params = parse_skill_action_params(&args, "removeFromCommon")?;
                self.remove_from_common(params)?;
                Ok(void_result())
            }
            "deleteSkill" => {
                let params = parse_skill_action_params(&args, "deleteSkill")?;
                self.delete_skill(params)?;
                Ok(void_result())
            }
            other => Err(crate::util::method_not_found(other)),
        }
    }

    // ── Public API ──────────────────────────────────────────────────────────

    pub fn list(
        &self,
        workspace_path: String,
        workspace_identity: Option<String>,
        provider: Option<String>,
    ) -> AssetResult<SkillsListResult> {
        let capability = self.capability();
        let _ = provider;
        let discovery = self.discover_skills(
            &workspace_path,
            workspace_identity.as_deref(),
            capability.user_scope_available,
        );
        let enabled_by_path = self.read_enabled_map();
        let skills = discovery
            .skills
            .into_iter()
            .map(|mut skill| {
                skill.enabled = enabled_by_path
                    .get(&normalize_skill_config_path(&skill.path))
                    .copied()
                    .unwrap_or(true);
                skill
            })
            .collect();
        Ok(SkillsListResult {
            skills,
            capability,
            diagnostics: discovery.diagnostics,
        })
    }

    pub fn set_enabled(&self, params: SkillSetEnabledParams) -> AssetResult<()> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let capability = self.capability();
        let discovery = self.discover_skills(
            &params.workspace_path,
            params.workspace_identity.as_deref(),
            capability.user_scope_available,
        );
        let skill = discovery
            .skills
            .iter()
            .find(|skill| skill.id == params.skill_id)
            .ok_or_else(|| plain_error(format!("Skill not found: {}", params.skill_id)))?;
        let mut enabled_by_path = self.read_enabled_map();
        enabled_by_path.insert(normalize_skill_config_path(&skill.path), params.enabled);
        self.write_enabled_map(&enabled_by_path)
    }

    pub fn build_prompt_context(
        &self,
        params: SkillPromptContextParams,
    ) -> AssetResult<SkillsPromptContext> {
        let mentioned_names = collect_mentioned_skill_names(&params.prompt);
        if mentioned_names.is_empty() {
            return Ok(SkillsPromptContext {
                prompt: params.prompt,
                activated_skill_names: Vec::new(),
            });
        }
        let listed = self.list(
            params.workspace_path.clone(),
            params.workspace_identity.clone(),
            params.provider.clone(),
        )?;
        let activated: Vec<SkillSummary> = listed
            .skills
            .into_iter()
            .filter(|skill| skill.enabled && mentioned_names.contains(&skill.name))
            .collect();
        if activated.is_empty() {
            return Ok(SkillsPromptContext {
                prompt: params.prompt,
                activated_skill_names: Vec::new(),
            });
        }
        let activated_skill_names: Vec<String> =
            activated.iter().map(|skill| skill.name.clone()).collect();
        self.append_audit_log(
            &params.workspace_path,
            params.workspace_identity.as_deref(),
            &activated_skill_names,
        )?;
        let block = build_activated_skills_prompt_block(&activated);
        Ok(SkillsPromptContext {
            prompt: format!("{}\n\n{}", params.prompt, block),
            activated_skill_names,
        })
    }

    pub fn copy_to_common(&self, params: SkillActionParams) -> AssetResult<CopySkillResult> {
        let listed = self.list(
            params.workspace_path.clone(),
            params.workspace_identity.clone(),
            None,
        )?;
        let skill = listed
            .skills
            .iter()
            .find(|skill| skill.id == params.skill_id)
            .ok_or_else(|| plain_error(format!("Skill not found: {}", params.skill_id)))?;
        let source_dir = Path::new(&skill.path)
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| plain_error(format!("Skill not found: {}", params.skill_id)))?;
        let dir_name = source_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let common_root = if skill.scope == "workspace" {
            Self::workspace_witcode_skill_root(&params.workspace_path)
        } else {
            self.user_witcode_skill_root()
        };
        let target_dir = common_root.join(&dir_name);
        if path_exists(&target_dir) {
            return Err(plain_error(format!("通用目录已存在同名技能: {dir_name}")));
        }
        ensure_dir(&common_root)?;
        copy_dir_recursive(&source_dir, &target_dir)?;
        Ok(CopySkillResult {
            new_path: path_to_string(&target_dir.join(SKILL_FILE_NAME)),
        })
    }

    pub fn remove_from_common(&self, params: SkillActionParams) -> AssetResult<()> {
        let listed = self.list(
            params.workspace_path.clone(),
            params.workspace_identity.clone(),
            None,
        )?;
        let skill = listed
            .skills
            .iter()
            .find(|skill| skill.id == params.skill_id)
            .ok_or_else(|| plain_error(format!("Skill not found: {}", params.skill_id)))?;
        let normalized_path = skill.path.replace('\\', "/").to_lowercase();
        let user_common_root = path_to_string(&self.user_witcode_skill_root())
            .replace('\\', "/")
            .to_lowercase();
        let workspace_common_root =
            path_to_string(&Self::workspace_witcode_skill_root(&params.workspace_path))
                .replace('\\', "/")
                .to_lowercase();
        let in_user_common = normalized_path.contains(&format!("{user_common_root}/"));
        let in_workspace_common = normalized_path.contains(&format!("{workspace_common_root}/"));
        if !in_user_common && !in_workspace_common {
            return Err(plain_error("该技能不在通用目录中"));
        }
        let skill_dir = Path::new(&skill.path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(&skill.path));
        remove_path_recursive(&skill_dir)
    }

    pub fn delete_skill(&self, params: SkillActionParams) -> AssetResult<()> {
        let listed = self.list(
            params.workspace_path.clone(),
            params.workspace_identity.clone(),
            None,
        )?;
        let skill = listed
            .skills
            .iter()
            .find(|skill| skill.id == params.skill_id)
            .ok_or_else(|| plain_error(format!("Skill not found: {}", params.skill_id)))?;
        if skill.scope == "plugin" {
            return Err(plain_error("插件提供的技能不可单独删除，请卸载对应插件"));
        }
        let source_path = skill.source_path.as_deref().unwrap_or(&skill.path);
        let skill_dir = Path::new(source_path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(source_path));
        let skill_leaf_name = skill_dir
            .file_name()
            .map(|name| name.to_owned())
            .unwrap_or_default();
        let parent_dir = skill_dir.parent().map(Path::to_path_buf);
        let canonical_parent = parent_dir
            .as_deref()
            .and_then(|parent| canonicalize_path(parent).ok());
        let Some(canonical_parent) = canonical_parent else {
            return Err(plain_error(format!("该技能不可删除: {}", skill.path)));
        };

        let mut allowed_roots = self.resolve_ancestor_workspace_roots(&params.workspace_path);
        allowed_roots.push(self.user_witcode_skill_root());
        allowed_roots.push(self.user_agents_skill_root());
        let contained = allowed_roots.iter().any(|root| {
            let canonical_root =
                canonicalize_path(root).unwrap_or_else(|_| normalize_lexical(root));
            crate::util::path_is_inside(&canonical_root, &canonical_parent)
        });
        if !contained {
            return Err(plain_error(format!("该技能不可删除: {}", skill.path)));
        }
        let target = canonical_parent.join(&skill_leaf_name);
        remove_path_recursive(&target)
    }

    // ── Capabilities & roots ────────────────────────────────────────────────

    fn capability(&self) -> SkillsCapability {
        if self.is_desktop_runtime {
            SkillsCapability {
                user_scope_available: true,
                user_scope_reason: None,
            }
        } else {
            SkillsCapability {
                user_scope_available: false,
                user_scope_reason: Some("desktop_only".to_owned()),
            }
        }
    }

    fn resolve_ancestor_workspace_roots(&self, workspace_path: &str) -> Vec<PathBuf> {
        let workspace = PathBuf::from(workspace_path);
        let worktree_root = find_worktree_root(&workspace);
        let base_directories: Vec<PathBuf> = match worktree_root {
            None => vec![workspace.clone()],
            Some(root) => {
                let mut dirs = Vec::new();
                let mut current = workspace.clone();
                loop {
                    dirs.push(current.clone());
                    if current == root {
                        break;
                    }
                    match current.parent() {
                        Some(parent) if parent != current => current = parent.to_path_buf(),
                        _ => break,
                    }
                }
                dirs
            }
        };
        let mut roots = Vec::new();
        for dir in base_directories {
            roots.push(dir.join(".witcode").join("skills"));
            roots.push(dir.join(".agents").join("skills"));
        }
        roots
    }

    fn plugin_skill_root_descriptors(&self) -> Vec<SkillRootDescriptor> {
        let config_map = read_user_config_lossy(&self.cli_config_path());
        let config = read_plugin_config(&config_map);
        if !config.enabled {
            return Vec::new();
        }
        let home = self.home_dir();
        let plugin_storage_root = resolve_plugin_storage_root(&home, &config.storage_dir);
        let mut candidates: Vec<PluginRootCandidate> = Vec::new();
        for dir in &config.dirs {
            candidates.push(PluginRootCandidate {
                default_enabled: true,
                marketplace: WITCODE_INLINE_PLUGIN_MARKETPLACE.to_owned(),
                root_path: resolve_config_path(&home, dir),
            });
        }
        for root_path in scan_official_plugin_cache_root_paths(&plugin_storage_root) {
            candidates.push(PluginRootCandidate {
                default_enabled: false,
                marketplace: WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID.to_owned(),
                root_path,
            });
        }
        for installed in read_installed_plugin_roots(&plugin_storage_root) {
            candidates.push(PluginRootCandidate {
                default_enabled: installed.default_enabled,
                marketplace: installed.marketplace,
                root_path: installed.root_path,
            });
        }

        let mut descriptors = Vec::new();
        let mut seen_plugin_ids: HashSet<String> = HashSet::new();
        for candidate in candidates {
            let Some(manifest) = read_plugin_manifest_strict(&candidate.root_path) else {
                continue;
            };
            let plugin_id = format!("{}@{}", manifest.name, candidate.marketplace);
            if candidate.marketplace == WITCODE_OFFICIAL_PLUGIN_MARKETPLACE_ID
                && config.suppressed_builtins.iter().any(|id| id == &plugin_id)
            {
                continue;
            }
            if !seen_plugin_ids.insert(plugin_id.clone()) {
                continue;
            }
            let default_enabled = candidate.default_enabled
                || crate::util::is_default_enabled_official_plugin(&plugin_id);
            let enabled = config
                .enabled_plugins
                .get(&plugin_id)
                .copied()
                .unwrap_or(default_enabled);
            if !enabled {
                continue;
            }
            let roots = resolve_plugin_skill_roots(&candidate.root_path, &manifest);
            for root_path in roots {
                descriptors.push(SkillRootDescriptor {
                    scope: "plugin".to_owned(),
                    root_path,
                    plugin_name: Some(manifest.name.clone()),
                    plugin_id: Some(plugin_id.clone()),
                });
            }
        }
        descriptors
    }

    // ── Discovery ───────────────────────────────────────────────────────────

    fn discover_skills(
        &self,
        workspace_path: &str,
        _workspace_identity: Option<&str>,
        include_user_skills: bool,
    ) -> DiscoveryResult {
        let workspace_roots = dedupe_paths(self.resolve_ancestor_workspace_roots(workspace_path));
        let mut roots: Vec<SkillRootDescriptor> = workspace_roots
            .into_iter()
            .map(|root_path| SkillRootDescriptor {
                scope: "workspace".to_owned(),
                root_path,
                plugin_name: None,
                plugin_id: None,
            })
            .collect();
        if include_user_skills {
            roots.push(SkillRootDescriptor {
                scope: "user".to_owned(),
                root_path: self.user_witcode_skill_root(),
                plugin_name: None,
                plugin_id: None,
            });
            roots.push(SkillRootDescriptor {
                scope: "user".to_owned(),
                root_path: self.user_agents_skill_root(),
                plugin_name: None,
                plugin_id: None,
            });
        }
        roots.extend(self.plugin_skill_root_descriptors());

        let mut diagnostics: Vec<SkillDiagnostic> = Vec::new();
        let mut skills: Vec<SkillSummary> = Vec::new();
        let mut seen_skill_paths: HashSet<String> = HashSet::new();
        let user_witcode_skill_name_keys = if include_user_skills {
            self.collect_skill_name_keys_in_root(&self.user_witcode_skill_root())
        } else {
            HashSet::new()
        };

        let standalone_roots = filter_nested_scan_roots(
            &roots
                .iter()
                .filter(|root| root.scope != "plugin")
                .map(|root| root.root_path.clone())
                .collect::<Vec<_>>(),
        );
        let mut scan_input: Vec<PathBuf> = standalone_roots;
        scan_input.extend(
            roots
                .iter()
                .filter(|root| root.scope == "plugin")
                .map(|root| root.root_path.clone()),
        );
        let scan_root_paths = dedupe_scan_roots_by_realpath(&scan_input);
        let root_by_path: HashMap<String, SkillRootDescriptor> = roots
            .into_iter()
            .map(|root| (path_to_string(&root.root_path), root))
            .collect();

        let user_agents_root = path_to_string(&self.user_agents_skill_root());
        let user_witcode_root = self.user_witcode_skill_root();

        for root_path in scan_root_paths {
            let Some(root) = root_by_path.get(&path_to_string(&root_path)) else {
                continue;
            };
            if !path_exists(&root.root_path) {
                continue;
            }
            let skill_paths = collect_skill_markdown_paths(
                &root.root_path,
                &mut diagnostics,
                root.scope == "plugin",
            );
            for skill_path in skill_paths {
                let root_text = path_to_string(&root.root_path);
                if root_text == user_agents_root {
                    let skill_dir_name = Path::new(&skill_path)
                        .parent()
                        .and_then(|parent| parent.file_name())
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if path_exists(
                        &user_witcode_root
                            .join(&skill_dir_name)
                            .join(SKILL_FILE_NAME),
                    ) {
                        continue;
                    }
                    if user_witcode_skill_name_keys.contains(&read_skill_name_key(&skill_path)) {
                        continue;
                    }
                }
                let canonical_skill_path = canonicalize_path(Path::new(&skill_path))
                    .map(|path| path_to_string(&path))
                    .unwrap_or_else(|_| skill_path.clone());
                if !seen_skill_paths.insert(canonical_skill_path.clone()) {
                    continue;
                }
                if !path_exists(Path::new(&skill_path)) {
                    continue;
                }
                let markdown = match std::fs::read_to_string(&skill_path) {
                    Ok(content) => content,
                    Err(error) => {
                        diagnostics.push(SkillDiagnostic {
                            code: "skill_read_failed".to_owned(),
                            severity: "warning".to_owned(),
                            message: error.to_string(),
                            path: Some(skill_path.clone()),
                            skill_name: None,
                        });
                        continue;
                    }
                };
                let parsed = read_frontmatter(&markdown);
                let skill_folder_name = Path::new(&skill_path)
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let raw_name = if parsed.has_frontmatter {
                    parsed.name.trim().to_owned()
                } else {
                    skill_folder_name.clone()
                };
                let resolved_name = if raw_name.is_empty() {
                    skill_folder_name
                } else {
                    raw_name
                };
                if resolved_name.is_empty() {
                    diagnostics.push(SkillDiagnostic {
                        code: "skill_missing_name".to_owned(),
                        severity: "error".to_owned(),
                        message: format!("Skill frontmatter must include a name: {skill_path}"),
                        path: Some(skill_path),
                        skill_name: None,
                    });
                    continue;
                }
                let mut description = if parsed.has_frontmatter {
                    parsed.description.trim().to_owned()
                } else {
                    String::new()
                };
                if description.encode_utf16().count() > MAX_DESCRIPTION_LENGTH {
                    description = truncate_description(&description, MAX_DESCRIPTION_LENGTH);
                    diagnostics.push(SkillDiagnostic {
                        code: "skill_description_too_long".to_owned(),
                        severity: "warning".to_owned(),
                        message: format!(
                            "Skill description exceeds {MAX_DESCRIPTION_LENGTH} characters and was truncated: {resolved_name}"
                        ),
                        path: Some(skill_path.clone()),
                        skill_name: Some(resolved_name.clone()),
                    });
                }
                let body = parsed.body.trim().to_owned();
                let metadata = read_skill_metadata(&skill_path);
                let id = format!(
                    "{WITCODE_PROVIDER}:{}:{resolved_name}:{}",
                    root.scope,
                    hash_stable_id_part(&canonical_skill_path)
                );
                skills.push(SkillSummary {
                    id,
                    name: resolved_name,
                    description,
                    body,
                    path: canonical_skill_path,
                    source_path: Some(skill_path),
                    scope: root.scope.clone(),
                    enabled: true,
                    plugin_name: root.plugin_name.clone(),
                    plugin_id: root.plugin_id.clone(),
                    metadata,
                });
            }
        }

        skills.sort_by(|left, right| {
            locale_compare(&left.name, &right.name)
                .then_with(|| locale_compare(&left.scope, &right.scope))
                .then_with(|| locale_compare(&left.path, &right.path))
        });
        DiscoveryResult {
            skills,
            diagnostics,
        }
    }

    fn collect_skill_name_keys_in_root(&self, root_path: &Path) -> HashSet<String> {
        let mut keys = HashSet::new();
        if !path_exists(root_path) {
            return keys;
        }
        let mut diagnostics = Vec::new();
        for skill_path in collect_skill_markdown_paths(root_path, &mut diagnostics, false) {
            keys.insert(read_skill_name_key(&skill_path));
        }
        keys
    }

    // ── Enabled-state persistence ───────────────────────────────────────────

    fn read_enabled_map(&self) -> HashMap<String, bool> {
        let config = read_user_config_lossy(&self.cli_config_path());
        read_skill_enabled_map(&config)
    }

    fn write_enabled_map(&self, next: &HashMap<String, bool>) -> AssetResult<()> {
        let mut entries: Vec<(&String, &bool)> = next.iter().collect();
        entries.sort_by(|(left, _), (right, _)| locale_compare(left, right));
        let owned: Vec<(String, bool)> = entries
            .into_iter()
            .map(|(path, enabled)| (path.clone(), *enabled))
            .collect();
        update_json_object_file_with(&self.cli_config_path(), move |mut config| {
            let mut skills_config = match config.remove("skills") {
                Some(Json::Object(map)) => map,
                _ => Map::new(),
            };
            for (path, enable) in &owned {
                let normalized = normalize_skill_config_path(path);
                if *enable {
                    skills_config.remove(&normalized);
                } else {
                    let mut entry = Map::new();
                    entry.insert("enable".to_owned(), Json::Bool(false));
                    skills_config.insert(normalized, Json::Object(entry));
                }
            }
            if !skills_config.is_empty() {
                config.insert("skills".to_owned(), Json::Object(skills_config));
            }
            config
        })
    }

    fn append_audit_log(
        &self,
        workspace_path: &str,
        workspace_identity: Option<&str>,
        activated_skill_names: &[String],
    ) -> AssetResult<()> {
        let settings_dir = self.home_dir().join(DATA_ROOT_DIR_NAME).join("v2");
        ensure_dir(&settings_dir)?;
        let log_path = settings_dir.join("skills-audit.log");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let line = json!({
            "createdAt": now_ms,
            "workspacePath": workspace_path,
            "workspaceIdentity": workspace_identity,
            "activatedSkillNames": activated_skill_names,
        });
        let mut line_text = serde_json::to_string(&line)
            .map_err(|error| plain_error(format!("Unable to serialize audit record: {error}")))?;
        line_text.push('\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|error| from_io(error, "open", &log_path))?;
        file.write_all(line_text.as_bytes())
            .map_err(|error| from_io(error, "write", &log_path))?;
        Ok(())
    }
}

struct DiscoveryResult {
    skills: Vec<SkillSummary>,
    diagnostics: Vec<SkillDiagnostic>,
}

struct SkillRootDescriptor {
    scope: String,
    root_path: PathBuf,
    plugin_name: Option<String>,
    plugin_id: Option<String>,
}

struct PluginRootCandidate {
    default_enabled: bool,
    marketplace: String,
    root_path: PathBuf,
}

fn resolve_plugin_skill_roots(
    root_path: &Path,
    manifest: &crate::plugins::PluginManifestSummary,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for raw_path in parse_path_list(manifest.skills.as_ref()) {
        if let Some(resolved) = resolve_inside(root_path, &raw_path) {
            roots.push(resolved);
        }
    }
    if roots.is_empty() && manifest.skills.is_none() {
        let default_root = root_path.join("skills");
        if path_exists(&default_root) {
            roots.push(default_root);
        }
    }
    roots
}

fn normalize_skill_config_path(path: &str) -> String {
    path.replace('\\', "/")
}

fn read_skill_enabled_map(config: &Map<String, Json>) -> HashMap<String, bool> {
    let mut result = HashMap::new();
    let Some(Json::Object(skills_config)) = config.get("skills") else {
        return result;
    };
    for (path, value) in skills_config {
        let Json::Object(entry) = value else {
            continue;
        };
        if let Some(enabled) = entry.get("enable").and_then(Json::as_bool) {
            result.insert(normalize_skill_config_path(path), enabled);
        }
    }
    result
}

// ── Walk / dedupe helpers ───────────────────────────────────────────────────

fn should_walk_skill_directory_entry(entry_name: &str) -> bool {
    if EXCLUDED_DIRECTORY_NAMES.contains(&entry_name) {
        return false;
    }
    if !entry_name.starts_with('.') {
        return true;
    }
    entry_name == ".system"
}

fn collect_skill_markdown_paths(
    root_path: &Path,
    diagnostics: &mut Vec<SkillDiagnostic>,
    stop_at_skill: bool,
) -> Vec<String> {
    let mut discovered: HashSet<String> = HashSet::new();
    for path in walk_skill_markdown_paths(root_path, diagnostics, stop_at_skill) {
        discovered.insert(path);
    }
    let mut paths: Vec<String> = discovered.into_iter().collect();
    paths.sort_by(|left, right| locale_compare(left, right));
    paths
}

fn walk_skill_markdown_paths(
    root_path: &Path,
    diagnostics: &mut Vec<SkillDiagnostic>,
    stop_at_skill: bool,
) -> Vec<String> {
    let mut results = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root_path.to_path_buf(), 0)];
    let mut visited_symlink_targets: HashSet<String> = HashSet::new();

    while let Some((dir, depth)) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries.flatten().collect::<Vec<_>>(),
            Err(error) => {
                diagnostics.push(SkillDiagnostic {
                    code: "skill_scan_failed".to_owned(),
                    severity: "warning".to_owned(),
                    message: error.to_string(),
                    path: Some(path_to_string(&dir)),
                    skill_name: None,
                });
                continue;
            }
        };
        let mut entries = entries;
        entries.sort_by_key(|entry| entry.file_name());
        let mut has_skill_file = false;
        let mut child_directories = Vec::new();
        let mut child_symlinks = Vec::new();
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if name == SKILL_FILE_NAME && !file_type.is_dir() {
                has_skill_file = true;
                continue;
            }
            if !should_walk_skill_directory_entry(&name) {
                continue;
            }
            let entry_path = dir.join(&name);
            if file_type.is_dir() {
                child_directories.push(entry_path);
            } else if file_type.is_symlink() {
                child_symlinks.push(entry_path);
            }
        }
        if has_skill_file {
            results.push(path_to_string(&dir.join(SKILL_FILE_NAME)));
            if stop_at_skill {
                continue;
            }
        }
        if depth >= MAX_SKILL_SCAN_DEPTH {
            continue;
        }
        for child_directory in child_directories {
            stack.push((child_directory, depth + 1));
        }
        for child_symlink in child_symlinks {
            let target_metadata = match std::fs::metadata(&child_symlink) {
                Ok(metadata) => metadata,
                Err(error) => {
                    diagnostics.push(SkillDiagnostic {
                        code: "skill_scan_failed".to_owned(),
                        severity: "warning".to_owned(),
                        message: error.to_string(),
                        path: Some(path_to_string(&child_symlink)),
                        skill_name: None,
                    });
                    continue;
                }
            };
            if !target_metadata.is_dir() {
                continue;
            }
            let canonical = canonicalize_path(&child_symlink)
                .map(|path| path_to_string(&path))
                .unwrap_or_else(|_| path_to_string(&child_symlink));
            if !visited_symlink_targets.insert(canonical) {
                continue;
            }
            stack.push((child_symlink, depth + 1));
        }
    }
    results
}

fn read_skill_name_key(skill_path: &str) -> String {
    let path = Path::new(skill_path);
    let fallback_name = path
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let parsed = read_frontmatter(&content);
            let raw_name = if parsed.has_frontmatter {
                parsed.name.trim().to_owned()
            } else {
                fallback_name.clone()
            };
            let name = if raw_name.is_empty() {
                fallback_name
            } else {
                raw_name
            };
            name.trim().to_lowercase()
        }
        Err(_) => fallback_name.trim().to_lowercase(),
    }
}

fn find_worktree_root(working_directory: &Path) -> Option<PathBuf> {
    let mut current = working_directory.to_path_buf();
    loop {
        if path_exists(&current.join(".git")) {
            return Some(current);
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return None,
        }
    }
}

fn dedupe_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for path in paths {
        if seen.insert(path.clone()) {
            result.push(path);
        }
    }
    result
}

fn normalize_scan_root_path(path: &Path) -> String {
    let text = path_to_string(path).replace('\\', "/");
    text.trim_end_matches('/').to_owned()
}

fn filter_nested_scan_roots(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut existing: HashSet<String> = HashSet::new();
    for path in paths {
        if path_exists(path) {
            existing.insert(normalize_scan_root_path(path));
        }
    }
    let normalized: Vec<String> = paths
        .iter()
        .map(|path| normalize_scan_root_path(path))
        .collect();
    paths
        .iter()
        .enumerate()
        .filter(|(index, path)| {
            let current = &normalized[*index];
            let _ = path;
            if !existing.contains(current) {
                return true;
            }
            !normalized.iter().enumerate().any(|(other_index, other)| {
                other_index != *index
                    && existing.contains(other)
                    && other.starts_with(&format!("{current}/"))
            })
        })
        .map(|(_, path)| path.clone())
        .collect()
}

fn dedupe_scan_roots_by_realpath(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for path in paths {
        let mut canonical = normalize_scan_root_path(path);
        if path_exists(path) {
            if let Ok(real) = canonicalize_path(path) {
                canonical = normalize_scan_root_path(&real);
            }
        }
        if !seen.insert(canonical) {
            continue;
        }
        result.push(path.clone());
    }
    result
}

// ── Frontmatter parsing ─────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct ParsedSkillFrontmatter {
    has_frontmatter: bool,
    name: String,
    description: String,
    body: String,
}

fn strip_loose_inline_quotes(value: &str) -> String {
    let trimmed = value.trim();
    let mut result = trimmed;
    if result.starts_with('"') || result.starts_with('\'') {
        result = &result[1..];
    }
    if result.ends_with('"') || result.ends_with('\'') {
        result = &result[..result.len() - 1];
    }
    result.to_owned()
}

fn read_loose_frontmatter_fields(frontmatter_text: &str) -> (String, String) {
    let mut name = String::new();
    let mut description = String::new();
    let lines: Vec<&str> = frontmatter_text.split('\n').collect();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let Some(colon_index) = line.find(':') else {
            index += 1;
            continue;
        };
        let key = line[..colon_index].trim();
        let raw_value = line[colon_index + 1..].trim();
        if key == "name" {
            name = strip_loose_inline_quotes(raw_value);
        } else if key == "description" {
            let block_style = raw_value.chars().next();
            if matches!(block_style, Some('|') | Some('>')) {
                let mut block_lines: Vec<String> = Vec::new();
                let mut next_index = index + 1;
                while next_index < lines.len() {
                    let next_line = lines[next_index];
                    if !next_line.starts_with(' ') && !next_line.starts_with('\t') {
                        break;
                    }
                    block_lines.push(strip_leading_whitespace_chars(next_line, 2));
                    index = next_index;
                    next_index += 1;
                }
                description = if block_style == Some('>') {
                    block_lines.join(" ")
                } else {
                    block_lines.join("\n")
                };
            } else {
                description = strip_loose_inline_quotes(raw_value);
            }
        }
        index += 1;
    }
    (name, description)
}

fn strip_leading_whitespace_chars(line: &str, max_chars: usize) -> String {
    let mut boundary = 0;
    for (removed, (index, ch)) in line.char_indices().enumerate() {
        if removed >= max_chars || !ch.is_whitespace() {
            break;
        }
        boundary = index + ch.len_utf8();
    }
    line[boundary..].to_owned()
}

fn has_yaml_unsafe_loose_inline_field(frontmatter_text: &str) -> bool {
    for line in frontmatter_text.split('\n') {
        let Some(colon_index) = line.find(':') else {
            continue;
        };
        let key = line[..colon_index].trim();
        if key != "name" && key != "description" {
            continue;
        }
        let raw_value = line[colon_index + 1..].trim();
        if raw_value.is_empty()
            || raw_value.starts_with('"')
            || raw_value.starts_with('\'')
            || raw_value.starts_with('|')
            || raw_value.starts_with('>')
        {
            continue;
        }
        if raw_value.contains(": ") {
            return true;
        }
    }
    false
}

fn split_frontmatter_and_leaked_body(frontmatter_text: &str) -> (String, String) {
    let lines: Vec<&str> = frontmatter_text.split('\n').collect();
    let leaked_index = lines
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(index, line)| is_markdown_heading(line).then_some(index));
    match leaked_index {
        None => (frontmatter_text.to_owned(), String::new()),
        Some(index) => (
            lines[..index].join("\n").trim_end().to_owned(),
            lines[index..].join("\n").trim().to_owned(),
        ),
    }
}

fn is_markdown_heading(line: &str) -> bool {
    let hashes = line.chars().take_while(|ch| *ch == '#').count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    let rest = &line[hashes..];
    let Some(first) = rest.chars().next() else {
        return false;
    };
    first.is_whitespace() && rest.trim_start().chars().next().is_some()
}

fn read_frontmatter(content: &str) -> ParsedSkillFrontmatter {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let frontmatter_match = extract_frontmatter(&normalized);
    let Some((frontmatter_text, body_after)) = frontmatter_match else {
        return ParsedSkillFrontmatter {
            has_frontmatter: false,
            name: String::new(),
            description: String::new(),
            body: normalized.trim().to_owned(),
        };
    };
    let (metadata_text, leaked_body) = split_frontmatter_and_leaked_body(&frontmatter_text);
    let body_parts: Vec<String> = [leaked_body, body_after]
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect();
    let body = body_parts.join("\n\n").trim().to_owned();
    let (name, description) = read_loose_frontmatter_fields(&metadata_text);
    // Upstream falls back to loose fields when YAML parsing fails; because the
    // native port has no YAML dependency it uses the same loose reader for all
    // inputs (which is the authoritative fallback for historical skills).
    let _ = has_yaml_unsafe_loose_inline_field(&metadata_text);
    ParsedSkillFrontmatter {
        has_frontmatter: true,
        name,
        description,
        body,
    }
}

/// Mirrors `^---\n([\s\S]*?)\n---(?:\n|$)` and returns `(frontmatter, body_after)`.
fn extract_frontmatter(normalized: &str) -> Option<(String, String)> {
    if !normalized.starts_with("---\n") {
        return None;
    }
    let lines: Vec<&str> = normalized.split('\n').collect();
    let end_index = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| **line == "---")
        .map(|(index, _)| index)?;
    let frontmatter = lines[1..end_index].join("\n");
    let body_after = if end_index + 1 < lines.len() {
        lines[end_index + 1..].join("\n")
    } else {
        String::new()
    };
    Some((frontmatter, body_after))
}

fn truncate_description(value: &str, max_units: usize) -> String {
    if value.encode_utf16().count() <= max_units {
        return value.to_owned();
    }
    let mut result = String::new();
    let mut units = 0;
    for ch in value.chars() {
        let width = ch.len_utf16();
        if units + width > max_units {
            break;
        }
        result.push(ch);
        units += width;
    }
    result
}

fn read_skill_metadata(skill_path: &str) -> Option<SkillMetadata> {
    let meta_path = Path::new(skill_path).parent()?.join(SKILL_META_FILE_NAME);
    let raw = std::fs::read_to_string(meta_path).ok()?;
    let Json::Object(map) = read_json_lossy_text(&raw)? else {
        return None;
    };
    let mut metadata = SkillMetadata {
        slug: None,
        version: None,
        owner_id: None,
        published_at: None,
    };
    if let Some(slug) = map.get("slug").and_then(Json::as_str) {
        if !slug.trim().is_empty() {
            metadata.slug = Some(slug.trim().to_owned());
        }
    }
    if let Some(version) = map.get("version").and_then(Json::as_str) {
        if !version.trim().is_empty() {
            metadata.version = Some(version.trim().to_owned());
        }
    }
    if let Some(owner_id) = map.get("ownerId").and_then(Json::as_str) {
        if !owner_id.trim().is_empty() {
            metadata.owner_id = Some(owner_id.trim().to_owned());
        }
    }
    if let Some(published_at) = map.get("publishedAt").and_then(Json::as_f64) {
        if published_at.is_finite() {
            metadata.published_at = Some(published_at);
        }
    }
    if metadata.slug.is_none()
        && metadata.version.is_none()
        && metadata.owner_id.is_none()
        && metadata.published_at.is_none()
    {
        None
    } else {
        Some(metadata)
    }
}

fn read_json_lossy_text(raw: &str) -> Option<Json> {
    serde_json::from_str(raw).ok()
}

// ── Prompt context helpers ──────────────────────────────────────────────────

fn collect_mentioned_skill_names(prompt: &str) -> HashSet<String> {
    let bytes = prompt.as_bytes();
    let mut names = HashSet::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut cursor = start;
        let is_lower_alnum = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        if cursor < bytes.len() && is_lower_alnum(bytes[cursor]) {
            cursor += 1;
            while cursor < bytes.len() && is_lower_alnum(bytes[cursor]) {
                cursor += 1;
            }
            loop {
                if cursor < bytes.len() && bytes[cursor] == b'-' {
                    let mut next = cursor + 1;
                    if next < bytes.len() && is_lower_alnum(bytes[next]) {
                        next += 1;
                        while next < bytes.len() && is_lower_alnum(bytes[next]) {
                            next += 1;
                        }
                        cursor = next;
                        continue;
                    }
                }
                break;
            }
            names.insert(prompt[start..cursor].to_owned());
            index = cursor;
        } else {
            index += 1;
        }
    }
    names
}

fn escape_xml_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn build_activated_skills_prompt_block(skills: &[SkillSummary]) -> String {
    let mut lines = vec!["<available_skills>".to_owned()];
    for skill in skills {
        lines.push(format!(
            "<activated_skill name=\"{}\" path=\"{}\">",
            escape_xml_attribute(&skill.name),
            escape_xml_attribute(&skill.path)
        ));
        lines.push(skill.body.clone());
        lines.push("</activated_skill>".to_owned());
    }
    lines.push("</available_skills>".to_owned());
    lines.join("\n")
}

// ── Filesystem copy/remove helpers ──────────────────────────────────────────

fn copy_dir_recursive(source: &Path, target: &Path) -> AssetResult<()> {
    ensure_dir(target)?;
    let entries = std::fs::read_dir(source).map_err(|error| from_io(error, "scandir", source))?;
    for entry in entries.flatten() {
        let entry_path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| from_io(error, "stat", &entry_path))?;
        let target_path = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry_path, &target_path)?;
        } else if file_type.is_symlink() {
            let metadata = std::fs::metadata(&entry_path)
                .map_err(|error| from_io(error, "stat", &entry_path))?;
            if metadata.is_dir() {
                copy_dir_recursive(&entry_path, &target_path)?;
            } else {
                std::fs::copy(&entry_path, &target_path)
                    .map_err(|error| from_io(error, "cp", &entry_path))?;
            }
        } else {
            std::fs::copy(&entry_path, &target_path)
                .map_err(|error| from_io(error, "cp", &entry_path))?;
        }
    }
    Ok(())
}

fn remove_path_recursive(path: &Path) -> AssetResult<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(from_io(error, "lstat", path)),
    };
    if metadata.file_type().is_symlink() {
        if std::fs::remove_file(path).is_err() {
            let _ = std::fs::remove_dir(path);
        }
        return Ok(());
    }
    if metadata.is_dir() {
        std::fs::remove_dir_all(path).map_err(|error| from_io(error, "rm", path))
    } else {
        std::fs::remove_file(path).map_err(|error| from_io(error, "rm", path))
    }
}

// ── Parameter parsing ───────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SkillSetEnabledParams {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub provider: Option<String>,
    pub scope: Option<String>,
    pub skill_id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct SkillPromptContextParams {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub provider: Option<String>,
    pub prompt: String,
}

#[derive(Debug, Clone)]
pub struct SkillActionParams {
    pub workspace_path: String,
    pub workspace_identity: Option<String>,
    pub skill_id: String,
}

struct WorkspaceParams {
    workspace_path: String,
    workspace_identity: Option<String>,
    provider: Option<String>,
}

fn parse_workspace_params(
    args: &[&witcode_rpc::Value],
    method: &str,
) -> AssetResult<WorkspaceParams> {
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    let workspace_path = match json.get("workspacePath") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => {
            return Err(invalid_params(
                method,
                "field 'workspacePath' must be a string",
            ))
        }
        None => {
            return Err(invalid_params(
                method,
                "missing required field 'workspacePath'",
            ))
        }
    };
    let optional_string = |key: &str| -> AssetResult<Option<String>> {
        match json.get(key) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(invalid_params(
                method,
                format!("field '{key}' must be a string"),
            )),
        }
    };
    Ok(WorkspaceParams {
        workspace_path,
        workspace_identity: optional_string("workspaceIdentity")?,
        provider: optional_string("provider")?,
    })
}

fn parse_set_enabled_params(args: &[&witcode_rpc::Value]) -> AssetResult<SkillSetEnabledParams> {
    let method = "setEnabled";
    let base = parse_workspace_params(args, method)?;
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    let skill_id = match json.get("skillId") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => return Err(invalid_params(method, "field 'skillId' must be a string")),
        None => return Err(invalid_params(method, "missing required field 'skillId'")),
    };
    let enabled = match json.get("enabled") {
        Some(Json::Bool(flag)) => *flag,
        Some(_) => return Err(invalid_params(method, "field 'enabled' must be a boolean")),
        None => return Err(invalid_params(method, "missing required field 'enabled'")),
    };
    let scope = match json.get("scope") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) => Some(text.clone()),
        Some(_) => return Err(invalid_params(method, "field 'scope' must be a string")),
    };
    Ok(SkillSetEnabledParams {
        workspace_path: base.workspace_path,
        workspace_identity: base.workspace_identity,
        provider: base.provider,
        scope,
        skill_id,
        enabled,
    })
}

fn parse_prompt_context_params(
    args: &[&witcode_rpc::Value],
) -> AssetResult<SkillPromptContextParams> {
    let method = "buildPromptContext";
    let base = parse_workspace_params(args, method)?;
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    let prompt = match json.get("prompt") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => return Err(invalid_params(method, "field 'prompt' must be a string")),
        None => return Err(invalid_params(method, "missing required field 'prompt'")),
    };
    Ok(SkillPromptContextParams {
        workspace_path: base.workspace_path,
        workspace_identity: base.workspace_identity,
        provider: base.provider,
        prompt,
    })
}

fn parse_skill_action_params(
    args: &[&witcode_rpc::Value],
    method: &str,
) -> AssetResult<SkillActionParams> {
    let base = parse_workspace_params(args, method)?;
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    let skill_id = match json.get("skillId") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => return Err(invalid_params(method, "field 'skillId' must be a string")),
        None => return Err(invalid_params(method, "missing required field 'skillId'")),
    };
    Ok(SkillActionParams {
        workspace_path: base.workspace_path,
        workspace_identity: base.workspace_identity,
        skill_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_block_scalar_and_leaked_heading() {
        let parsed = read_frontmatter(
            "---\nname: demo\ndescription: |\n  line one\n  line two\n\n# Leaked heading\nbody text\n---\nactual body",
        );
        assert!(parsed.has_frontmatter);
        assert_eq!(parsed.name, "demo");
        assert_eq!(parsed.description, "line one\nline two");
        assert_eq!(parsed.body, "# Leaked heading\nbody text\n\nactual body");
    }

    #[test]
    fn frontmatter_missing_falls_back_to_body() {
        let parsed = read_frontmatter("just markdown\n");
        assert!(!parsed.has_frontmatter);
        assert_eq!(parsed.body, "just markdown");
    }

    #[test]
    fn mentioned_skill_names_regex() {
        let names =
            collect_mentioned_skill_names("use $my-skill and $skill2 plus $Bad and $$lower1");
        assert!(names.contains("my-skill"));
        assert!(names.contains("skill2"));
        assert!(names.contains("lower1"));
        assert!(!names.iter().any(|name| name.starts_with("Bad")));
    }
}
