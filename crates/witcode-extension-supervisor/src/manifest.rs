//! Plugin manifest validation and extension declaration resolution.
//!
//! Mirrors the vendor rules in
//! `ui/vendor/witcode/shared/src/extension-host/manifest.ts`,
//! `manifestSlots.ts` and `staticTable.ts`. The Window Host is the owner of the
//! static table; this crate only validates the subset needed to build an
//! [`ExtensionDeclaration`] for the Node extension host, and additionally
//! carries the supervisor-side grant/protocol policy used for capability
//! authorization.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};

use crate::errors::SupervisorError;
use crate::grants::{
    normalize_grants, ExtensionGrant, ExtensionProtocols, PluginPolicy, EXTENSION_API_VERSION,
};

pub const PLUGIN_MANIFEST_CANDIDATES: [&str; 3] = [
    ".witcode-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".codex-plugin/plugin.json",
];

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("invalid manifest at {path}: {reason}")]
    Invalid { path: String, reason: String },
    #[error(
        "incompatible extension manifest: requires extension API {required}, host provides {host}"
    )]
    Incompatible { required: String, host: String },
    #[error("failed to read manifest: {0}")]
    Io(#[from] std::io::Error),
}

impl ManifestError {
    fn invalid(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Invalid {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

/// The declaration sent to the Node extension host (`extensionDeclarationSchema`
/// in `staticTable.ts`). Policy fields are kept only on the Rust side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionDeclaration {
    pub plugin_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub root_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    #[serde(default)]
    pub activation_events: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub views: Vec<String>,
    #[serde(default)]
    pub slot_items: Vec<String>,
    /// Manifest-declared grants (normalized).
    #[serde(default)]
    pub grants: Vec<ExtensionGrant>,
    /// Effective user grants. Defaults to empty (fail-closed).
    #[serde(default)]
    pub granted_grants: Vec<ExtensionGrant>,
    #[serde(default)]
    pub protocols: ExtensionProtocols,
}

impl ExtensionDeclaration {
    pub fn policy(&self) -> PluginPolicy {
        PluginPolicy {
            declared_grants: self.grants.clone(),
            granted_grants: self.granted_grants.clone(),
            protocols: self.protocols.clone(),
        }
    }

    pub fn with_granted_grants(mut self, grants: Vec<ExtensionGrant>) -> Self {
        self.granted_grants = normalize_grants(&grants);
        self
    }

    pub fn with_protocols(mut self, protocols: ExtensionProtocols) -> Self {
        self.protocols = protocols;
        self
    }

    /// Wire shape sent to the Node host: only the vendor declaration fields.
    pub fn to_wire(&self) -> WireExtensionDeclaration {
        WireExtensionDeclaration {
            plugin_id: self.plugin_id.clone(),
            version: self.version.clone(),
            root_path: self.root_path.clone(),
            data_path: self.data_path.clone(),
            main: self.main.clone(),
            activation_events: self.activation_events.clone(),
            commands: self.commands.clone(),
            views: self.views.clone(),
            slot_items: self.slot_items.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireExtensionDeclaration {
    pub plugin_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub root_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    #[serde(default)]
    pub activation_events: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub views: Vec<String>,
    #[serde(default)]
    pub slot_items: Vec<String>,
}

/// `ExtensionDeclarations`: the whole declaration set pushed by the host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Declarations {
    #[serde(default)]
    pub plugins: Vec<ExtensionDeclaration>,
}

impl Declarations {
    pub fn new(plugins: Vec<ExtensionDeclaration>) -> Self {
        Self { plugins }
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for plugin in &self.plugins {
            if plugin.plugin_id.is_empty() {
                return Err("pluginId must be a non-empty string".into());
            }
            if !seen.insert(plugin.plugin_id.as_str()) {
                return Err(format!("duplicate pluginId: {}", plugin.plugin_id));
            }
            if plugin.root_path.is_empty() {
                return Err(format!("{}: rootPath must be non-empty", plugin.plugin_id));
            }
            if let Some(main) = &plugin.main {
                if !is_safe_relative_main(main) {
                    return Err(format!(
                        "{}: main must be a path inside the plugin root",
                        plugin.plugin_id
                    ));
                }
            }
            for id in plugin
                .commands
                .iter()
                .chain(plugin.views.iter())
                .chain(plugin.slot_items.iter())
            {
                if !is_extension_local_id(id) {
                    return Err(format!("{}: invalid local id: {id}", plugin.plugin_id));
                }
            }
            for event in &plugin.activation_events {
                let valid = event == "onAvailable"
                    || event
                        .strip_prefix("onCommand:")
                        .map(is_extension_local_id)
                        .unwrap_or(false)
                    || event
                        .strip_prefix("onView:")
                        .map(is_extension_local_id)
                        .unwrap_or(false);
                if !valid {
                    return Err(format!(
                        "{}: unknown activation event: {event}",
                        plugin.plugin_id
                    ));
                }
            }
            if plugin.protocols.sessions == Some(0) || plugin.protocols.rows == Some(0) {
                return Err(format!(
                    "{}: protocol versions must be positive integers",
                    plugin.plugin_id
                ));
            }
        }
        Ok(())
    }

    pub fn to_wire_json(&self) -> Json {
        let plugins: Vec<WireExtensionDeclaration> = self
            .plugins
            .iter()
            .map(ExtensionDeclaration::to_wire)
            .collect();
        json!({ "plugins": plugins })
    }

    pub fn decode(value: &Json) -> Result<Self, SupervisorError> {
        let declarations: Self = serde_json::from_value(value.clone())
            .map_err(|error| SupervisorError::invalid_input(format!("declarations: {error}")))?;
        declarations
            .validate()
            .map_err(SupervisorError::invalid_input)?;
        Ok(declarations)
    }
}

pub fn is_safe_relative_main(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return false;
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    !value.split(['/', '\\']).any(|part| part == "..")
}

fn is_extension_local_id(value: &str) -> bool {
    let length = value.chars().count();
    (1..=64).contains(&length)
        && value.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '.' | '_' | '-')
        })
}

fn is_icon_name(value: &str) -> bool {
    let length = value.chars().count();
    (1..=48).contains(&length)
        && value.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

fn is_localized_title(value: &Json) -> bool {
    match value {
        Json::String(text) => {
            let length = text.chars().count();
            (1..=80).contains(&length)
        }
        Json::Object(map) => {
            !map.is_empty()
                && map.iter().all(|(key, text)| {
                    let key_len = key.chars().count();
                    let text = text.as_str().map(|text| text.chars().count());
                    (2..=16).contains(&key_len)
                        && matches!(text, Some(len) if (1..=80).contains(&len))
                })
        }
        _ => false,
    }
}

fn reject_unknown_fields(
    map: &Map<String, Json>,
    allowed: &[&str],
    root: &str,
    base: &str,
) -> Result<(), ManifestError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            let path = if base.is_empty() {
                format!("{root}.{key}")
            } else {
                format!("{root}.{base}.{key}")
            };
            return Err(ManifestError::invalid(
                path,
                format!("unknown field: {key}"),
            ));
        }
    }
    Ok(())
}

fn parse_version(value: &str) -> Option<(bool, u64, u64, u64)> {
    let (caret, rest) = match value.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let mut parts = rest.split('.');
    let major = parse_version_part(parts.next()?)?;
    let minor = parse_version_part(parts.next()?)?;
    let patch = parse_version_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((caret, major, minor, patch))
}

fn parse_version_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

fn is_engine_compatible(range: &str, host_version: &str) -> bool {
    let Some((caret, req_major, req_minor, req_patch)) = parse_version(range) else {
        return false;
    };
    let Some((_, host_major, host_minor, host_patch)) = parse_version(host_version) else {
        return false;
    };
    if !caret {
        return (req_major, req_minor, req_patch) == (host_major, host_minor, host_patch);
    }
    if req_major != host_major {
        return false;
    }
    if req_major == 0 && req_minor != host_minor {
        return false;
    }
    (host_major, host_minor, host_patch) >= (req_major, req_minor, req_patch)
}

/// Loads a plugin's manifest from the standard candidate directories and builds
/// its extension declaration. `granted_grants` always starts empty; the caller
/// applies user grants explicitly.
pub fn load_plugin_declaration(
    plugin_root: &Path,
    plugin_id: Option<&str>,
    data_path: Option<&Path>,
) -> Result<ExtensionDeclaration, ManifestError> {
    let mut manifest_path: Option<PathBuf> = None;
    for candidate in PLUGIN_MANIFEST_CANDIDATES {
        let path = plugin_root.join(candidate);
        if path.is_file() {
            manifest_path = Some(path);
            break;
        }
    }
    let manifest_path = manifest_path.ok_or_else(|| {
        ManifestError::invalid(
            "plugin.json",
            "manifest not found (looked in .witcode-plugin, .claude-plugin, .codex-plugin)",
        )
    })?;
    let text = fs::read_to_string(&manifest_path)?;
    let raw: Json = serde_json::from_str(&text).map_err(|error| {
        ManifestError::invalid(
            manifest_path.to_string_lossy(),
            format!("invalid JSON: {error}"),
        )
    })?;
    resolve_plugin_declaration(
        &raw,
        plugin_id,
        plugin_root,
        data_path,
        EXTENSION_API_VERSION,
    )
}

/// Validates a raw `plugin.json` object and produces its declaration.
pub fn resolve_plugin_declaration(
    raw: &Json,
    plugin_id: Option<&str>,
    plugin_root: &Path,
    data_path: Option<&Path>,
    host_version: &str,
) -> Result<ExtensionDeclaration, ManifestError> {
    let root = raw.as_object().ok_or_else(|| {
        ManifestError::invalid("plugin.json", "plugin.json must be a JSON object")
    })?;
    let plugin_id = match plugin_id {
        Some(id) if !id.is_empty() => id.to_owned(),
        _ => root
            .get("name")
            .and_then(Json::as_str)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                ManifestError::invalid("plugin.json", "name must be a non-empty string")
            })?,
    };
    let version = match root.get("version") {
        Some(Json::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(Json::Null) | None => None,
        Some(_) => {
            return Err(ManifestError::invalid(
                "plugin.json.version",
                "version must be a string",
            ))
        }
    };
    let extension = root
        .get("extension")
        .ok_or_else(|| ManifestError::invalid("extension", "missing extension section"))?;
    let extension = extension
        .as_object()
        .ok_or_else(|| ManifestError::invalid("extension", "extension must be an object"))?;

    reject_unknown_fields(
        extension,
        &[
            "engines",
            "main",
            "activationEvents",
            "grants",
            "protocols",
            "contributes",
        ],
        "extension",
        "",
    )?;

    // Step 1: engines.witcode probe.
    let engines = extension
        .get("engines")
        .and_then(Json::as_object)
        .ok_or_else(|| {
            ManifestError::invalid("extension.engines", "engines.witcode is required")
        })?;
    reject_unknown_fields(engines, &["witcode"], "extension.engines", "")?;
    let required = engines
        .get("witcode")
        .and_then(Json::as_str)
        .ok_or_else(|| {
            ManifestError::invalid("extension.engines.witcode", "engines.witcode is required")
        })?;
    if parse_version(required).is_none() {
        return Err(ManifestError::invalid(
            "extension.engines.witcode",
            "engines.witcode must be ^x.y.z or x.y.z",
        ));
    }
    if !is_engine_compatible(required, host_version) {
        return Err(ManifestError::Incompatible {
            required: required.to_owned(),
            host: host_version.to_owned(),
        });
    }

    // Step 2: strict manifest validation.
    let main = match extension.get("main") {
        None | Some(Json::Null) => None,
        Some(Json::String(text)) if is_safe_relative_main(text) => Some(text.clone()),
        Some(_) => {
            return Err(ManifestError::invalid(
                "extension.main",
                "main must be a path inside the plugin root",
            ))
        }
    };

    let mut grants = Vec::new();
    if let Some(raw_grants) = extension.get("grants") {
        let items = raw_grants
            .as_array()
            .ok_or_else(|| ManifestError::invalid("extension.grants", "grants must be an array"))?;
        for (index, item) in items.iter().enumerate() {
            let grant = item
                .as_str()
                .and_then(ExtensionGrant::parse)
                .ok_or_else(|| {
                    ManifestError::invalid(format!("extension.grants[{index}]"), "unknown grant")
                })?;
            grants.push(grant);
        }
    }

    let protocols = match extension.get("protocols") {
        None | Some(Json::Null) => ExtensionProtocols::default(),
        Some(Json::Object(map)) => {
            reject_unknown_fields(map, &["sessions", "rows"], "extension.protocols", "")?;
            let read_protocol = |key: &str| -> Result<Option<u32>, ManifestError> {
                match map.get(key) {
                    None | Some(Json::Null) => Ok(None),
                    Some(value) => {
                        let number = value
                            .as_u64()
                            .filter(|number| *number > 0 && *number <= u32::MAX as u64)
                            .ok_or_else(|| {
                                ManifestError::invalid(
                                    format!("extension.protocols.{key}"),
                                    "protocol version must be a positive integer",
                                )
                            })?;
                        Ok(Some(number as u32))
                    }
                }
            };
            ExtensionProtocols {
                sessions: read_protocol("sessions")?,
                rows: read_protocol("rows")?,
            }
        }
        Some(_) => {
            return Err(ManifestError::invalid(
                "extension.protocols",
                "protocols must be an object",
            ))
        }
    };

    let mut commands = Vec::new();
    let mut views = Vec::new();
    if let Some(contributes) = extension.get("contributes") {
        let contributes = contributes.as_object().ok_or_else(|| {
            ManifestError::invalid("extension.contributes", "contributes must be an object")
        })?;
        reject_unknown_fields(
            contributes,
            &["commands", "views"],
            "extension.contributes",
            "",
        )?;
        let mut command_ids = HashSet::new();
        if let Some(raw_commands) = contributes.get("commands") {
            let items = raw_commands.as_array().ok_or_else(|| {
                ManifestError::invalid(
                    "extension.contributes.commands",
                    "commands must be an array",
                )
            })?;
            for (index, item) in items.iter().enumerate() {
                let path = format!("extension.contributes.commands[{index}]");
                let map = item
                    .as_object()
                    .ok_or_else(|| ManifestError::invalid(&path, "command must be an object"))?;
                reject_unknown_fields(map, &["id", "title"], &path, "")?;
                let id = map
                    .get("id")
                    .and_then(Json::as_str)
                    .filter(|id| is_extension_local_id(id))
                    .ok_or_else(|| {
                        ManifestError::invalid(
                            format!("{path}.id"),
                            "id must use lowercase letters, digits, '.', '_' or '-'",
                        )
                    })?;
                let title = map
                    .get("title")
                    .filter(|title| is_localized_title(title))
                    .ok_or_else(|| {
                        ManifestError::invalid(format!("{path}.title"), "invalid title")
                    })?;
                let _ = title;
                if !command_ids.insert(id.to_owned()) {
                    return Err(ManifestError::invalid(
                        format!("{path}.id"),
                        format!("duplicate command id: {id}"),
                    ));
                }
                commands.push(id.to_owned());
            }
        }
        let mut view_ids = HashSet::new();
        if let Some(raw_views) = contributes.get("views") {
            let items = raw_views.as_array().ok_or_else(|| {
                ManifestError::invalid("extension.contributes.views", "views must be an array")
            })?;
            for (index, item) in items.iter().enumerate() {
                let path = format!("extension.contributes.views[{index}]");
                let map = item
                    .as_object()
                    .ok_or_else(|| ManifestError::invalid(&path, "view must be an object"))?;
                reject_unknown_fields(map, &["id", "title", "icon", "scope"], &path, "")?;
                let id = map
                    .get("id")
                    .and_then(Json::as_str)
                    .filter(|id| is_extension_local_id(id))
                    .ok_or_else(|| {
                        ManifestError::invalid(
                            format!("{path}.id"),
                            "id must use lowercase letters, digits, '.', '_' or '-'",
                        )
                    })?;
                if !map.get("title").map(is_localized_title).unwrap_or(false) {
                    return Err(ManifestError::invalid(
                        format!("{path}.title"),
                        "invalid title",
                    ));
                }
                if let Some(icon) = map.get("icon") {
                    if !icon.as_str().map(is_icon_name).unwrap_or(false) {
                        return Err(ManifestError::invalid(
                            format!("{path}.icon"),
                            "invalid icon name",
                        ));
                    }
                }
                if let Some(scope) = map.get("scope") {
                    if scope.as_str() != Some("app") {
                        return Err(ManifestError::invalid(
                            format!("{path}.scope"),
                            "scope must be \"app\"",
                        ));
                    }
                }
                if !view_ids.insert(id.to_owned()) {
                    return Err(ManifestError::invalid(
                        format!("{path}.id"),
                        format!("duplicate view id: {id}"),
                    ));
                }
                views.push(id.to_owned());
            }
        }
    }

    // Activation events: explicit events plus derived onCommand / onView.
    let mut activation_events = Vec::new();
    let mut seen_events = HashSet::new();
    if let Some(raw_events) = extension.get("activationEvents") {
        let items = raw_events.as_array().ok_or_else(|| {
            ManifestError::invalid(
                "extension.activationEvents",
                "activationEvents must be an array",
            )
        })?;
        for (index, item) in items.iter().enumerate() {
            let path = format!("extension.activationEvents[{index}]");
            let event = item
                .as_str()
                .ok_or_else(|| ManifestError::invalid(&path, "unknown activation event"))?;
            let valid = if event == "onAvailable" {
                true
            } else if let Some(id) = event.strip_prefix("onCommand:") {
                is_extension_local_id(id) && commands.iter().any(|command| command == id)
            } else if let Some(id) = event.strip_prefix("onView:") {
                is_extension_local_id(id) && views.iter().any(|view| view == id)
            } else {
                false
            };
            if !valid {
                return Err(ManifestError::invalid(
                    &path,
                    format!("unknown activation event: {event}"),
                ));
            }
            if seen_events.insert(event.to_owned()) {
                activation_events.push(event.to_owned());
            }
        }
    }
    for command in &commands {
        let event = format!("onCommand:{command}");
        if seen_events.insert(event.clone()) {
            activation_events.push(event);
        }
    }
    for view in &views {
        let event = format!("onView:{view}");
        if seen_events.insert(event.clone()) {
            activation_events.push(event);
        }
    }

    let slot_items = parse_slot_item_ids(root.get("slots"), &commands, &views);

    Ok(ExtensionDeclaration {
        plugin_id,
        version,
        root_path: plugin_root.to_string_lossy().into_owned(),
        data_path: data_path.map(|path| path.to_string_lossy().into_owned()),
        main,
        activation_events,
        commands,
        views,
        slot_items,
        grants: normalize_grants(&grants),
        granted_grants: Vec::new(),
        protocols,
    })
}

fn slot_allows(slot: &str, kind: &str) -> Option<usize> {
    match (slot, kind) {
        ("composer.status", "command") => Some(1),
        ("sidePane.launcher", "view") => Some(5),
        ("nav.primary", "view" | "surface") => Some(1),
        ("file.viewer", "view" | "surface") => Some(5),
        ("composer.mention", "command" | "tool") => Some(3),
        _ => None,
    }
}

fn parse_slot_item_ids(raw: Option<&Json>, commands: &[String], views: &[String]) -> Vec<String> {
    let Some(slots) = raw.and_then(Json::as_object) else {
        return Vec::new();
    };
    let mut ids = HashSet::new();
    let mut out = Vec::new();
    for (slot, entries) in slots {
        let Some(entries) = entries.as_array() else {
            continue;
        };
        let max = match slot.as_str() {
            "composer.status" => 1,
            "sidePane.launcher" => 5,
            "nav.primary" => 1,
            "file.viewer" => 5,
            "composer.mention" => 3,
            _ => continue,
        };
        for (index, entry) in entries.iter().enumerate() {
            if index >= max {
                break;
            }
            let Some(map) = entry.as_object() else {
                continue;
            };
            let allowed: &[&str] = if slot == "file.viewer" {
                &["id", "target", "title", "icon", "order", "fileExtensions"]
            } else {
                &["id", "target", "title", "icon", "order"]
            };
            if map.keys().any(|key| !allowed.contains(&key.as_str())) {
                continue;
            }
            let Some(id) = map
                .get("id")
                .and_then(Json::as_str)
                .filter(|id| is_extension_local_id(id))
            else {
                continue;
            };
            if !ids.insert(id.to_owned()) {
                continue;
            }
            if map
                .get("title")
                .map(|title| !is_localized_title(title))
                .unwrap_or(false)
            {
                continue;
            }
            if map
                .get("icon")
                .map(|icon| !icon.as_str().map(is_icon_name).unwrap_or(false))
                .unwrap_or(false)
            {
                continue;
            }
            if let Some(order) = map.get("order") {
                let valid_order = order
                    .as_i64()
                    .map(|value| (-1000..=1000).contains(&value))
                    .unwrap_or(false);
                if !valid_order {
                    continue;
                }
            }
            if slot == "file.viewer" {
                let valid_extensions = map
                    .get("fileExtensions")
                    .and_then(Json::as_array)
                    .map(|items| {
                        !items.is_empty()
                            && items.len() <= 20
                            && items
                                .iter()
                                .all(|item| item.as_str().map(is_file_extension).unwrap_or(false))
                    })
                    .unwrap_or(false);
                if !valid_extensions {
                    continue;
                }
            }
            let Some(target) = map.get("target").and_then(Json::as_object) else {
                continue;
            };
            if target.len() != 1 {
                continue;
            }
            let Some((kind, target_value)) = target.iter().next() else {
                continue;
            };
            if slot_allows(slot, kind).is_none() {
                continue;
            }
            let target_id = match target_value.as_str() {
                Some(id) if !id.is_empty() => id,
                _ => continue,
            };
            match kind.as_str() {
                "command" => {
                    if !is_extension_local_id(target_id) || !commands.iter().any(|c| c == target_id)
                    {
                        continue;
                    }
                }
                "view" => {
                    if !is_extension_local_id(target_id) || !views.iter().any(|v| v == target_id) {
                        continue;
                    }
                }
                "surface" | "tool" => {
                    if target_id.chars().count() > 128 {
                        continue;
                    }
                }
                _ => continue,
            }
            out.push(id.to_owned());
        }
    }
    out
}

fn is_file_extension(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('.') else {
        return false;
    };
    let length = rest.chars().count();
    if !(1..=32).contains(&length) {
        return false;
    }
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
}

#[cfg(test)]
impl ExtensionDeclaration {
    fn validate_for_test(&self) {
        Declarations::new(vec![self.clone()])
            .validate()
            .expect("declaration validates");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grants::ExtensionProtocols;
    use std::path::Path;

    fn base_manifest(extension: Json) -> Json {
        json!({
            "name": "demo",
            "version": "1.0.0",
            "extension": extension
        })
    }

    #[test]
    fn resolves_valid_manifest_with_derived_activation_and_slots() {
        let raw = base_manifest(json!({
            "engines": { "witcode": "^1.4.0" },
            "main": "./extension.js",
            "grants": ["notifications", "sessions.read", "sessions.write"],
            "protocols": { "sessions": 1, "rows": 4 },
            "contributes": {
                "commands": [{ "id": "echo", "title": "Echo" }],
                "views": [{ "id": "panel", "title": "Panel", "icon": "activity" }]
            }
        }));
        let mut raw = raw;
        raw["slots"] = json!({
            "composer.status": [{ "id": "status", "target": { "command": "echo" } }],
            "sidePane.launcher": [{ "id": "open-panel", "target": { "view": "panel" } }],
            "nav.primary": [{ "id": "broken", "target": { "view": "missing" } }],
            "future.slot": [{ "id": "later", "target": { "view": "panel" } }]
        });
        let declaration = resolve_plugin_declaration(
            &raw,
            None,
            Path::new("/tmp/demo"),
            Some(Path::new("/tmp/data")),
            EXTENSION_API_VERSION,
        )
        .expect("valid manifest");
        assert_eq!(declaration.plugin_id, "demo");
        assert_eq!(declaration.main.as_deref(), Some("./extension.js"));
        assert_eq!(declaration.commands, vec!["echo"]);
        assert_eq!(declaration.views, vec!["panel"]);
        assert_eq!(
            declaration.activation_events,
            vec!["onCommand:echo", "onView:panel"]
        );
        assert_eq!(declaration.slot_items, vec!["status", "open-panel"]);
        assert_eq!(
            declaration.grants,
            vec![ExtensionGrant::SessionsWrite, ExtensionGrant::Notifications]
        );
        assert!(declaration.granted_grants.is_empty());
        assert_eq!(
            declaration.protocols,
            ExtensionProtocols {
                sessions: Some(1),
                rows: Some(4)
            }
        );
        declaration.validate_for_test();
        assert_eq!(
            declaration.to_wire(),
            WireExtensionDeclaration {
                plugin_id: "demo".into(),
                version: Some("1.0.0".into()),
                root_path: "/tmp/demo".into(),
                data_path: Some("/tmp/data".into()),
                main: Some("./extension.js".into()),
                activation_events: vec!["onCommand:echo".into(), "onView:panel".into()],
                commands: vec!["echo".into()],
                views: vec!["panel".into()],
                slot_items: vec!["status".into(), "open-panel".into()],
            }
        );
    }

    #[test]
    fn validates_fixture_manifest_files() {
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/extension-supervisor");
        let demo = load_plugin_declaration(
            &fixtures.join("demo-plugin"),
            None,
            Some(Path::new("/tmp/demo-data")),
        )
        .expect("demo fixture manifest");
        assert_eq!(demo.plugin_id, "demo-plugin");
        assert_eq!(demo.main.as_deref(), Some("./extension.js"));
        assert!(demo.commands.contains(&"echo".to_owned()));
        assert!(demo.commands.contains(&"crash".to_owned()));
        assert!(demo.slot_items.contains(&"status".to_owned()));
        assert!(demo.activation_events.contains(&"onAvailable".to_owned()));

        let broken = load_plugin_declaration(
            &fixtures.join("broken-plugin"),
            None,
            Some(Path::new("/tmp/broken-data")),
        )
        .expect("broken fixture manifest");
        assert_eq!(broken.plugin_id, "broken-plugin");
    }

    #[test]
    fn rejects_invalid_and_incompatible_manifests() {
        let bad_engine = base_manifest(json!({ "engines": { "witcode": "1.4" } }));
        let error = resolve_plugin_declaration(
            &bad_engine,
            None,
            Path::new("/tmp/x"),
            None,
            EXTENSION_API_VERSION,
        )
        .unwrap_err();
        assert!(matches!(error, ManifestError::Invalid { .. }));

        let incompatible = base_manifest(json!({ "engines": { "witcode": "^2.0.0" } }));
        let error = resolve_plugin_declaration(
            &incompatible,
            None,
            Path::new("/tmp/x"),
            None,
            EXTENSION_API_VERSION,
        )
        .unwrap_err();
        assert!(matches!(error, ManifestError::Incompatible { .. }));

        let unknown_field = base_manifest(json!({
            "engines": { "witcode": "^1.4.0" },
            "contributes": { "commands": [{ "id": "open", "titel": "typo" }] }
        }));
        let error = resolve_plugin_declaration(
            &unknown_field,
            None,
            Path::new("/tmp/x"),
            None,
            EXTENSION_API_VERSION,
        )
        .unwrap_err();
        match error {
            ManifestError::Invalid { path, .. } => {
                assert_eq!(path, "extension.contributes.commands[0].titel")
            }
            other => panic!("unexpected: {other}"),
        }

        let escaping_main = base_manifest(json!({
            "engines": { "witcode": "^1.4.0" },
            "main": "../outside.js"
        }));
        assert!(resolve_plugin_declaration(
            &escaping_main,
            None,
            Path::new("/tmp/x"),
            None,
            EXTENSION_API_VERSION
        )
        .is_err());

        let absolute_main = base_manifest(json!({
            "engines": { "witcode": "^1.4.0" },
            "main": "C:\\outside.js"
        }));
        assert!(resolve_plugin_declaration(
            &absolute_main,
            None,
            Path::new("/tmp/x"),
            None,
            EXTENSION_API_VERSION
        )
        .is_err());

        let bad_event = base_manifest(json!({
            "engines": { "witcode": "^1.4.0" },
            "activationEvents": ["onCommand:missing"]
        }));
        assert!(resolve_plugin_declaration(
            &bad_event,
            None,
            Path::new("/tmp/x"),
            None,
            EXTENSION_API_VERSION
        )
        .is_err());
    }

    #[test]
    fn declarations_validate_and_round_trip() {
        let declarations = Declarations::new(vec![ExtensionDeclaration {
            plugin_id: "demo-plugin".into(),
            version: Some("1.0.0".into()),
            root_path: "/plugins/demo".into(),
            data_path: Some("/data/demo".into()),
            main: Some("./extension.js".into()),
            activation_events: vec!["onAvailable".into(), "onCommand:echo".into()],
            commands: vec!["echo".into()],
            views: vec![],
            slot_items: vec!["status".into()],
            grants: vec![ExtensionGrant::Notifications],
            granted_grants: vec![],
            protocols: ExtensionProtocols::default(),
        }]);
        declarations.validate().expect("valid");
        let wire = declarations.to_wire_json();
        assert_eq!(wire["plugins"][0]["pluginId"], "demo-plugin");
        assert_eq!(wire["plugins"][0]["slotItems"], json!(["status"]));
        assert!(wire["plugins"][0].get("grants").is_none());
        assert!(wire["plugins"][0].get("grantedGrants").is_none());
        assert!(wire["plugins"][0].get("protocols").is_none());

        let decoded = Declarations::decode(&json!({
            "plugins": [{
                "pluginId": "demo-plugin",
                "rootPath": "/plugins/demo",
                "main": "./extension.js",
                "activationEvents": ["onAvailable"],
                "commands": ["echo"],
                "views": [],
                "slotItems": []
            }]
        }))
        .expect("decode vendor declaration");
        assert_eq!(decoded.plugins[0].plugin_id, "demo-plugin");
        assert!(decoded.plugins[0].grants.is_empty());

        assert!(Declarations::decode(&json!({
            "plugins": [{ "pluginId": "", "rootPath": "/x" }]
        }))
        .is_err());
        assert!(Declarations::decode(&json!({
            "plugins": [{ "pluginId": "x", "rootPath": "/x", "main": "../escape.js" }]
        }))
        .is_err());
    }
}
