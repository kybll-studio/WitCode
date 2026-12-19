//! Pure static-table resolution for plugin extension manifests, slots and grants.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};

pub const EXTENSION_API_VERSION: &str = "1.4.0";
pub const EXTENSION_GRANTS: [&str; 4] = [
    "sessions.read",
    "sessions.write",
    "sessions.fullAccess",
    "notifications",
];
pub const EXTENSION_SESSION_CONSENT_REVISION: i64 = 2;

/// Orders grants according to the upstream enum order and drops grants covered by a
/// stronger grant (`sessions.write` covers `sessions.read`, `fullAccess` covers both).
pub fn normalize_grants(input: &[String]) -> Vec<String> {
    let contains = |grant: &str| input.iter().any(|item| item == grant);
    let mut out = Vec::new();
    if contains("sessions.fullAccess") {
        out.push("sessions.fullAccess".to_owned());
    } else {
        if contains("sessions.write") {
            out.push("sessions.write".to_owned());
        } else if contains("sessions.read") {
            out.push("sessions.read".to_owned());
        }
    }
    if contains("notifications") {
        out.push("notifications".to_owned());
    }
    out
}

/// Validates a grant name.
pub fn is_valid_grant(grant: &str) -> bool {
    EXTENSION_GRANTS.contains(&grant)
}

fn grant_rank(grant: &str) -> Option<u8> {
    match grant {
        "sessions.read" => Some(1),
        "sessions.write" => Some(2),
        "sessions.fullAccess" => Some(3),
        "notifications" => Some(1),
        _ => None,
    }
}

/// True when `held` covers `requested` (only session grants form the read→write→fullAccess chain;
/// notifications is a standalone grant).
pub fn grant_covers(held: &str, requested: &str) -> bool {
    if held == requested {
        return true;
    }
    let (Some(held_rank), Some(requested_rank)) = (grant_rank(held), grant_rank(requested)) else {
        return false;
    };
    let held_sessions = held.starts_with("sessions.");
    let requested_sessions = requested.starts_with("sessions.");
    held_sessions && requested_sessions && held_rank >= requested_rank
}

/// True when every grant in `declared` is covered by at least one grant in `held`.
pub fn grants_cover_all(held: &[String], declared: &[String]) -> bool {
    declared.iter().all(|requested| {
        held.iter()
            .any(|candidate| grant_covers(candidate, requested))
    })
}

/// True when a grant is one of the session tiers.
pub fn is_session_grant(grant: &str) -> bool {
    grant.starts_with("sessions.")
}

/// Session grants of `grants` covered by upstream `grantCovers`.
pub fn session_grants(grants: &[String]) -> Vec<String> {
    grants
        .iter()
        .filter(|grant| is_session_grant(grant))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestIssue {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StaticCommand {
    pub id: String,
    pub plugin_id: String,
    pub title: Json,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StaticView {
    pub id: String,
    pub plugin_id: String,
    pub title: Json,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StaticSlotTarget {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StaticSlotItem {
    pub id: String,
    pub plugin_id: String,
    pub slot: String,
    pub order: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<Json>,
    pub target: StaticSlotTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_extensions: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum StaticExtension {
    Ok {
        #[serde(skip_serializing_if = "Option::is_none")]
        main: Option<String>,
        #[serde(rename = "activationEvents")]
        activation_events: Vec<String>,
        commands: Vec<StaticCommand>,
        views: Vec<StaticView>,
        grants: Vec<String>,
        protocols: Json,
    },
    Invalid {
        path: String,
        reason: String,
    },
    Incompatible {
        required: String,
        reason: String,
    },
}

impl StaticExtension {
    pub fn state_name(&self) -> &'static str {
        match self {
            StaticExtension::Ok { .. } => "ok",
            StaticExtension::Invalid { .. } => "invalid",
            StaticExtension::Incompatible { .. } => "incompatible",
        }
    }

    pub fn declared_grants(&self) -> &[String] {
        match self {
            StaticExtension::Ok { grants, .. } => grants,
            _ => &[],
        }
    }

    pub fn has_main(&self) -> bool {
        matches!(self, StaticExtension::Ok { main: Some(_), .. })
    }

    pub fn commands(&self) -> &[StaticCommand] {
        match self {
            StaticExtension::Ok { commands, .. } => commands,
            _ => &[],
        }
    }

    pub fn views(&self) -> &[StaticView] {
        match self {
            StaticExtension::Ok { views, .. } => views,
            _ => &[],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StaticPlugin {
    pub plugin_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub extension: Option<StaticExtension>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation: Option<String>,
    pub slot_items: Vec<StaticSlotItem>,
    pub problems: Vec<ManifestIssue>,
    pub ignored: Vec<ManifestIssue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionDeclaration {
    pub plugin_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub root_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    pub activation_events: Vec<String>,
    pub commands: Vec<String>,
    pub views: Vec<String>,
    pub slot_items: Vec<String>,
    /// Manifest-declared grants (normalized, upstream enum order).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<String>,
    /// Effective user grants computed by the runtime. Always serialized (empty means
    /// fail-closed) so the consumer never has to guess between "absent" and "not granted".
    #[serde(default, rename = "grantedGrants")]
    pub granted_grants: Vec<String>,
    /// Declared protocol versions (`{sessions?, rows?}`), matching the supervisor's
    /// `ExtensionProtocols` object shape.
    #[serde(default, skip_serializing_if = "Json::is_null")]
    pub protocols: Json,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionDeclarations {
    pub plugins: Vec<ExtensionDeclaration>,
}

/// Plugin identity input for static-table resolution.
#[derive(Debug, Clone)]
pub struct PluginSourceInfo {
    pub plugin_id: String,
    pub name: String,
    pub version: Option<String>,
    pub root_path: String,
    pub data_path: Option<String>,
}

// ── path formatting ──────────────────────────────────────────────────────────

fn format_path(root: &str, parts: &[PathPart]) -> String {
    let mut out = root.to_owned();
    for part in parts {
        match part {
            PathPart::Key(key) => {
                let is_ident = {
                    let mut chars = key.chars();
                    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_' || ch == '$')
                        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
                };
                if is_ident {
                    out.push('.');
                    out.push_str(key);
                } else {
                    out.push('[');
                    out.push_str(&Json::String(key.clone()).to_string());
                    out.push(']');
                }
            }
            PathPart::Index(index) => out.push_str(&format!("[{index}]")),
        }
    }
    out
}

#[derive(Debug, Clone)]
enum PathPart {
    Key(String),
    Index(usize),
}

fn key(name: &str) -> PathPart {
    PathPart::Key(name.to_owned())
}

fn push_issue(
    problems: &mut Vec<ManifestIssue>,
    root: &str,
    parts: &[PathPart],
    reason: impl Into<String>,
) {
    problems.push(ManifestIssue {
        path: format_path(root, parts),
        reason: reason.into(),
    });
}

// ── manifest validation ──────────────────────────────────────────────────────

enum Validation {
    Invalid { path: String, reason: String },
    Incompatible { required: String, reason: String },
}

struct ParsedExtension {
    main: Option<String>,
    commands: Vec<(String, Json)>,
    views: Vec<(String, Json, Option<String>, Option<String>)>,
    grants: Vec<String>,
    protocols: Json,
}

fn is_local_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.chars().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
}

fn is_icon_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 48
        && value
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn validate_localized_text(value: &Json) -> Result<(), &'static str> {
    match value {
        Json::String(text) => {
            if text.is_empty() || text.chars().count() > 80 {
                Err("title must be 1-80 characters")
            } else {
                Ok(())
            }
        }
        Json::Object(map) => {
            if map.is_empty() || map.len() > 16 {
                return Err("localized title must have 1-16 locales");
            }
            for (locale, text) in map {
                if locale.chars().count() < 2 || locale.chars().count() > 16 {
                    return Err("locale key must be 2-16 characters");
                }
                match text {
                    Json::String(text) if !text.is_empty() && text.chars().count() <= 80 => {}
                    _ => return Err("title must be 1-80 characters"),
                }
            }
            Ok(())
        }
        _ => Err("title must be a string or locale map"),
    }
}

fn unknown_key(object: &Map<String, Json>, allowed: &[&str]) -> Option<String> {
    object
        .keys()
        .find(|candidate| !allowed.contains(&candidate.as_str()))
        .cloned()
}

const WEB_ENDPOINT_FIELDS: [&str; 6] =
    ["id", "slot", "endpoint", "cardinality", "scope", "readOnly"];

fn web_endpoint_issue(root: &str, field: Option<&str>, reason: impl Into<String>) -> Validation {
    let parts: Vec<PathPart> = match field {
        Some(field) => vec![key("contributes"), key("web_endpoint"), key(field)],
        None => vec![key("contributes"), key("web_endpoint")],
    };
    Validation::Invalid {
        path: format_path(root, &parts),
        reason: reason.into(),
    }
}

fn is_web_endpoint_slot(value: &str) -> bool {
    if value.is_empty() || value.len() > 128 {
        return false;
    }
    let mut chars = value.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && chars.all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
}

fn is_web_endpoint_path(value: &str) -> bool {
    if value.is_empty() || value.len() > 256 || !value.starts_with('/') || value.contains("//") {
        return false;
    }
    if value.chars().any(|ch| {
        ch.is_ascii_control() || ch.is_ascii_whitespace() || matches!(ch, '\\' | '?' | '#')
    }) {
        return false;
    }
    !value
        .split('/')
        .any(|segment| segment == "." || segment == "..")
}

fn validate_web_endpoint(raw: &Json, root: &str) -> Result<(), Validation> {
    let Some(object) = raw.as_object() else {
        return Err(web_endpoint_issue(
            root,
            None,
            "contributes.web_endpoint must be an object",
        ));
    };
    if let Some(field) = unknown_key(object, &WEB_ENDPOINT_FIELDS) {
        return Err(web_endpoint_issue(
            root,
            Some(&field),
            format!("unknown field: {field}"),
        ));
    }
    for field in WEB_ENDPOINT_FIELDS {
        if !object.contains_key(field) {
            return Err(web_endpoint_issue(
                root,
                Some(field),
                format!("{field} is required"),
            ));
        }
    }
    if !matches!(object.get("id"), Some(Json::String(id)) if is_local_id(id)) {
        return Err(web_endpoint_issue(root, Some("id"), "invalid id"));
    }
    if !matches!(object.get("slot"), Some(Json::String(slot)) if is_web_endpoint_slot(slot)) {
        return Err(web_endpoint_issue(root, Some("slot"), "invalid slot"));
    }
    if !matches!(
        object.get("endpoint"),
        Some(Json::String(endpoint)) if is_web_endpoint_path(endpoint)
    ) {
        return Err(web_endpoint_issue(
            root,
            Some("endpoint"),
            "endpoint must start with / and be a valid path",
        ));
    }
    if !matches!(
        object.get("cardinality"),
        Some(Json::String(cardinality)) if cardinality == "one" || cardinality == "many"
    ) {
        return Err(web_endpoint_issue(
            root,
            Some("cardinality"),
            "cardinality must be \"one\" or \"many\"",
        ));
    }
    if !matches!(object.get("scope"), Some(Json::String(scope)) if scope == "session") {
        return Err(web_endpoint_issue(
            root,
            Some("scope"),
            "scope must be \"session\"",
        ));
    }
    match object.get("readOnly") {
        Some(Json::Bool(true)) => {}
        Some(Json::Bool(false)) => {
            return Err(web_endpoint_issue(
                root,
                Some("readOnly"),
                "readOnly must be true (false is rejected)",
            ))
        }
        _ => {
            return Err(web_endpoint_issue(
                root,
                Some("readOnly"),
                "readOnly must be true",
            ))
        }
    }
    Ok(())
}

fn validate_extension(raw: &Json, host_version: &str) -> Result<ParsedExtension, Validation> {
    let Some(object) = raw.as_object() else {
        return Err(Validation::Invalid {
            path: "extension".to_owned(),
            reason: "extension must be an object".to_owned(),
        });
    };
    let engines = match object.get("engines") {
        Some(Json::Object(engines)) => engines,
        Some(_) => {
            return Err(Validation::Invalid {
                path: "extension.engines".to_owned(),
                reason: "engines must be an object".to_owned(),
            })
        }
        None => {
            return Err(Validation::Invalid {
                path: "extension.engines".to_owned(),
                reason: "extension.engines is required".to_owned(),
            })
        }
    };
    let range = match engines.get("witcode") {
        Some(Json::String(text)) => text.clone(),
        Some(_) => {
            return Err(Validation::Invalid {
                path: "extension.engines.witcode".to_owned(),
                reason: "engines.witcode must be ^x.y.z or x.y.z".to_owned(),
            })
        }
        None => {
            return Err(Validation::Invalid {
                path: "extension.engines.witcode".to_owned(),
                reason: "engines.witcode is required".to_owned(),
            })
        }
    };
    if !valid_engine_range(&range) {
        return Err(Validation::Invalid {
            path: "extension.engines.witcode".to_owned(),
            reason: "engines.witcode must be ^x.y.z or x.y.z".to_owned(),
        });
    }
    if !engine_compatible(&range, host_version) {
        return Err(Validation::Incompatible {
            required: range.clone(),
            reason: format!("requires extension API {range}, host provides {host_version}"),
        });
    }

    let root = "extension";
    // Unknown top-level fields take priority to help authors find typos.
    if let Some(field) = unknown_key(
        object,
        &[
            "engines",
            "main",
            "activationEvents",
            "grants",
            "protocols",
            "contributes",
        ],
    ) {
        return Err(Validation::Invalid {
            path: format_path(root, &[key(&field)]),
            reason: format!("unknown field: {field}"),
        });
    }
    if let Some(field) = unknown_key(engines, &["witcode"]) {
        return Err(Validation::Invalid {
            path: format_path(root, &[key("engines"), key(&field)]),
            reason: format!("unknown field: {field}"),
        });
    }

    // main
    let main = match object.get("main") {
        None => None,
        Some(Json::String(value)) => {
            let invalid = value.is_empty()
                || value.starts_with('/')
                || value.starts_with('\\')
                || (value.len() >= 2
                    && value.as_bytes()[0].is_ascii_alphabetic()
                    && value.as_bytes()[1] == b':')
                || value.split(['/', '\\']).any(|part| part == "..");
            if invalid {
                return Err(Validation::Invalid {
                    path: format_path(root, &[key("main")]),
                    reason: "main must be a path inside the plugin root".to_owned(),
                });
            }
            Some(value.clone())
        }
        Some(_) => {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("main")]),
                reason: "main must be a path inside the plugin root".to_owned(),
            })
        }
    };

    // grants
    let mut grants: Vec<String> = Vec::new();
    if let Some(value) = object.get("grants") {
        let Some(items) = value.as_array() else {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("grants")]),
                reason: "grants must be an array".to_owned(),
            });
        };
        for (index, item) in items.iter().enumerate() {
            match item.as_str() {
                Some(grant) if is_valid_grant(grant) => grants.push(grant.to_owned()),
                _ => {
                    return Err(Validation::Invalid {
                        path: format_path(root, &[key("grants"), PathPart::Index(index)]),
                        reason: "invalid grant".to_owned(),
                    })
                }
            }
        }
    }
    let grants = normalize_grants(&grants);

    // protocols
    let mut protocols = Map::new();
    if let Some(value) = object.get("protocols") {
        let Some(protocol_object) = value.as_object() else {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("protocols")]),
                reason: "protocols must be an object".to_owned(),
            });
        };
        if let Some(field) = unknown_key(protocol_object, &["sessions", "rows"]) {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("protocols"), key(&field)]),
                reason: format!("unknown field: {field}"),
            });
        }
        for field in ["sessions", "rows"] {
            if let Some(value) = protocol_object.get(field) {
                match value.as_i64() {
                    // The supervisor's `ExtensionProtocols` stores `u32`; rejecting anything
                    // outside that range here keeps the pushed declarations decodable.
                    Some(number) if number > 0 && number <= i64::from(u32::MAX) => {
                        protocols.insert(field.to_owned(), json!(number));
                    }
                    _ => {
                        return Err(Validation::Invalid {
                            path: format_path(root, &[key("protocols"), key(field)]),
                            reason: "expected a positive integer".to_owned(),
                        })
                    }
                }
            }
        }
    }

    // contributes
    let mut commands: Vec<(String, Json)> = Vec::new();
    let mut views: Vec<(String, Json, Option<String>, Option<String>)> = Vec::new();
    let mut web_endpoint_declared = false;
    if let Some(contributes) = object.get("contributes") {
        let Some(contributes_obj) = contributes.as_object() else {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("contributes")]),
                reason: "contributes must be an object".to_owned(),
            });
        };
        if let Some(field) = unknown_key(contributes_obj, &["commands", "views", "web_endpoint"]) {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("contributes"), key(&field)]),
                reason: format!("unknown field: {field}"),
            });
        }
        if let Some(command_list) = contributes_obj.get("commands") {
            let Some(items) = command_list.as_array() else {
                return Err(Validation::Invalid {
                    path: format_path(root, &[key("contributes"), key("commands")]),
                    reason: "commands must be an array".to_owned(),
                });
            };
            let mut seen: Vec<String> = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let parts = [key("contributes"), key("commands"), PathPart::Index(index)];
                let Some(command) = item.as_object() else {
                    return Err(Validation::Invalid {
                        path: format_path(root, &parts),
                        reason: "command must be an object".to_owned(),
                    });
                };
                if let Some(field) = unknown_key(command, &["id", "title"]) {
                    return Err(Validation::Invalid {
                        path: format_path(
                            root,
                            &[
                                parts[0].clone(),
                                parts[1].clone(),
                                parts[2].clone(),
                                key(&field),
                            ],
                        ),
                        reason: format!("unknown field: {field}"),
                    });
                }
                let id = match command.get("id") {
                    Some(Json::String(id)) if is_local_id(id) => id.clone(),
                    _ => {
                        return Err(Validation::Invalid {
                            path: format_path(
                                root,
                                &[
                                    parts[0].clone(),
                                    parts[1].clone(),
                                    parts[2].clone(),
                                    key("id"),
                                ],
                            ),
                            reason: "invalid id".to_owned(),
                        })
                    }
                };
                let title = match command.get("title") {
                    Some(title) => {
                        if let Err(reason) = validate_localized_text(title) {
                            return Err(Validation::Invalid {
                                path: format_path(
                                    root,
                                    &[
                                        parts[0].clone(),
                                        parts[1].clone(),
                                        parts[2].clone(),
                                        key("title"),
                                    ],
                                ),
                                reason: reason.to_owned(),
                            });
                        }
                        title.clone()
                    }
                    None => {
                        return Err(Validation::Invalid {
                            path: format_path(
                                root,
                                &[
                                    parts[0].clone(),
                                    parts[1].clone(),
                                    parts[2].clone(),
                                    key("title"),
                                ],
                            ),
                            reason: "title is required".to_owned(),
                        })
                    }
                };
                if seen.contains(&id) {
                    return Err(Validation::Invalid {
                        path: format_path(
                            root,
                            &[
                                parts[0].clone(),
                                parts[1].clone(),
                                parts[2].clone(),
                                key("id"),
                            ],
                        ),
                        reason: format!("duplicate command id: {id}"),
                    });
                }
                seen.push(id.clone());
                commands.push((id, title));
            }
        }
        if let Some(view_list) = contributes_obj.get("views") {
            let Some(items) = view_list.as_array() else {
                return Err(Validation::Invalid {
                    path: format_path(root, &[key("contributes"), key("views")]),
                    reason: "views must be an array".to_owned(),
                });
            };
            let mut seen: Vec<String> = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let prefix = [key("contributes"), key("views"), PathPart::Index(index)];
                let Some(view) = item.as_object() else {
                    return Err(Validation::Invalid {
                        path: format_path(root, &prefix),
                        reason: "view must be an object".to_owned(),
                    });
                };
                if let Some(field) = unknown_key(view, &["id", "title", "icon", "scope"]) {
                    return Err(Validation::Invalid {
                        path: format_path(
                            root,
                            &[
                                prefix[0].clone(),
                                prefix[1].clone(),
                                prefix[2].clone(),
                                key(&field),
                            ],
                        ),
                        reason: format!("unknown field: {field}"),
                    });
                }
                let id = match view.get("id") {
                    Some(Json::String(id)) if is_local_id(id) => id.clone(),
                    _ => {
                        return Err(Validation::Invalid {
                            path: format_path(
                                root,
                                &[
                                    prefix[0].clone(),
                                    prefix[1].clone(),
                                    prefix[2].clone(),
                                    key("id"),
                                ],
                            ),
                            reason: "invalid id".to_owned(),
                        })
                    }
                };
                let title = match view.get("title") {
                    Some(title) => {
                        if let Err(reason) = validate_localized_text(title) {
                            return Err(Validation::Invalid {
                                path: format_path(
                                    root,
                                    &[
                                        prefix[0].clone(),
                                        prefix[1].clone(),
                                        prefix[2].clone(),
                                        key("title"),
                                    ],
                                ),
                                reason: reason.to_owned(),
                            });
                        }
                        title.clone()
                    }
                    None => {
                        return Err(Validation::Invalid {
                            path: format_path(
                                root,
                                &[
                                    prefix[0].clone(),
                                    prefix[1].clone(),
                                    prefix[2].clone(),
                                    key("title"),
                                ],
                            ),
                            reason: "title is required".to_owned(),
                        })
                    }
                };
                let icon = match view.get("icon") {
                    None => None,
                    Some(Json::String(icon)) if is_icon_name(icon) => Some(icon.clone()),
                    Some(_) => {
                        return Err(Validation::Invalid {
                            path: format_path(
                                root,
                                &[
                                    prefix[0].clone(),
                                    prefix[1].clone(),
                                    prefix[2].clone(),
                                    key("icon"),
                                ],
                            ),
                            reason: "invalid icon name".to_owned(),
                        })
                    }
                };
                let scope = match view.get("scope") {
                    None => None,
                    Some(Json::String(scope)) if scope == "app" => Some(scope.clone()),
                    Some(_) => {
                        return Err(Validation::Invalid {
                            path: format_path(
                                root,
                                &[
                                    prefix[0].clone(),
                                    prefix[1].clone(),
                                    prefix[2].clone(),
                                    key("scope"),
                                ],
                            ),
                            reason: "scope must be \"app\"".to_owned(),
                        })
                    }
                };
                if seen.contains(&id) {
                    return Err(Validation::Invalid {
                        path: format_path(
                            root,
                            &[
                                prefix[0].clone(),
                                prefix[1].clone(),
                                prefix[2].clone(),
                                key("id"),
                            ],
                        ),
                        reason: format!("duplicate view id: {id}"),
                    });
                }
                seen.push(id.clone());
                views.push((id, title, icon, scope));
            }
        }
        if let Some(web_endpoint) = contributes_obj.get("web_endpoint") {
            validate_web_endpoint(web_endpoint, root)?;
            web_endpoint_declared = true;
        }
    }

    // A read-only web endpoint declaration is declarative/host-served: it must not carry an
    // executable entry point or any write-capable grant.
    if web_endpoint_declared {
        if main.is_some() {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("main")]),
                reason: "main is not allowed when contributes.web_endpoint is declared".to_owned(),
            });
        }
        if grants.iter().any(|grant| grant != "sessions.read") {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("grants")]),
                reason: "web_endpoint plugins may only declare the sessions.read grant".to_owned(),
            });
        }
    }

    // activationEvents
    if let Some(value) = object.get("activationEvents") {
        let Some(items) = value.as_array() else {
            return Err(Validation::Invalid {
                path: format_path(root, &[key("activationEvents")]),
                reason: "activationEvents must be an array".to_owned(),
            });
        };
        for (index, item) in items.iter().enumerate() {
            let path_parts = [key("activationEvents"), PathPart::Index(index)];
            let Some(event) = item.as_str() else {
                return Err(Validation::Invalid {
                    path: format_path(root, &path_parts),
                    reason: "unknown activation event".to_owned(),
                });
            };
            let valid = event == "onAvailable"
                || event
                    .strip_prefix("onCommand:")
                    .map(is_local_id)
                    .unwrap_or(false)
                || event
                    .strip_prefix("onView:")
                    .map(is_local_id)
                    .unwrap_or(false);
            if !valid {
                return Err(Validation::Invalid {
                    path: format_path(root, &path_parts),
                    reason: "unknown activation event".to_owned(),
                });
            }
            if let Some(id) = event.strip_prefix("onCommand:") {
                if !commands.iter().any(|(command_id, _)| command_id == id) {
                    return Err(Validation::Invalid {
                        path: format_path(root, &path_parts),
                        reason: format!("activation event refers to an undeclared id: {event}"),
                    });
                }
            }
            if let Some(id) = event.strip_prefix("onView:") {
                if !views.iter().any(|(view_id, ..)| view_id == id) {
                    return Err(Validation::Invalid {
                        path: format_path(root, &path_parts),
                        reason: format!("activation event refers to an undeclared id: {event}"),
                    });
                }
            }
        }
    }

    Ok(ParsedExtension {
        main,
        commands,
        views,
        grants,
        protocols: Json::Object(protocols),
    })
}

fn parse_semver(text: &str) -> Option<(u64, u64, u64, bool)> {
    let (caret, rest) = match text.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let mut parts = rest.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, caret))
}

fn valid_engine_range(range: &str) -> bool {
    parse_semver(range).is_some()
}

/// Only `^x.y.z` and exact versions are supported; major versions must match the host.
pub fn engine_compatible(range: &str, host_version: &str) -> bool {
    let Some((major, minor, patch, caret)) = parse_semver(range) else {
        return false;
    };
    let Some((host_major, host_minor, host_patch, _)) = parse_semver(host_version) else {
        return false;
    };
    let required = (major, minor, patch);
    let host = (host_major, host_minor, host_patch);
    if !caret {
        return required == host;
    }
    if major != host_major {
        return false;
    }
    if major == 0 && minor != host_minor {
        return false;
    }
    host >= required
}

// ── slots ────────────────────────────────────────────────────────────────────

struct SlotDef {
    targets: &'static [&'static str],
    max_items: usize,
    file_viewer: bool,
}

fn slot_def(id: &str) -> Option<SlotDef> {
    match id {
        "composer.status" => Some(SlotDef {
            targets: &["command"],
            max_items: 1,
            file_viewer: false,
        }),
        "sidePane.launcher" => Some(SlotDef {
            targets: &["view"],
            max_items: 5,
            file_viewer: false,
        }),
        "nav.primary" => Some(SlotDef {
            targets: &["view", "surface"],
            max_items: 1,
            file_viewer: false,
        }),
        "file.viewer" => Some(SlotDef {
            targets: &["view", "surface"],
            max_items: 5,
            file_viewer: true,
        }),
        "composer.mention" => Some(SlotDef {
            targets: &["command", "tool"],
            max_items: 3,
            file_viewer: false,
        }),
        _ => None,
    }
}

struct ParsedSlotItem {
    slot: String,
    path: String,
    local_id: String,
    target_kind: String,
    target_local_id: String,
    order: i64,
    icon: Option<String>,
    title: Option<Json>,
    file_extensions: Option<Vec<String>>,
}

fn valid_extension_pattern(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 2 || bytes.len() > 32 || bytes[0] != b'.' {
        return false;
    }
    let first = bytes[1];
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes[2..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn parse_slots(
    raw: Option<&Json>,
    problems: &mut Vec<ManifestIssue>,
    ignored: &mut Vec<ManifestIssue>,
) -> Vec<ParsedSlotItem> {
    let mut items = Vec::new();
    let Some(raw) = raw else {
        return items;
    };
    let Some(slots_obj) = raw.as_object() else {
        push_issue(
            problems,
            "slots",
            &[],
            "slots must be an object keyed by slot id",
        );
        return items;
    };
    let mut seen_ids: Vec<String> = Vec::new();
    for (slot, entries) in slots_obj {
        let slot_path = format_path("slots", &[key(slot)]);
        let Some(def) = slot_def(slot) else {
            ignored.push(ManifestIssue {
                path: slot_path,
                reason: format!("unknown slot: {slot}"),
            });
            continue;
        };
        let Some(entries) = entries.as_array() else {
            problems.push(ManifestIssue {
                path: slot_path,
                reason: "slot items must be an array".to_owned(),
            });
            continue;
        };
        for (index, entry) in entries.iter().enumerate() {
            let path = format_path("slots", &[key(slot), PathPart::Index(index)]);
            if index >= def.max_items {
                problems.push(ManifestIssue {
                    path,
                    reason: format!(
                        "{slot} accepts at most {} item(s) per plugin",
                        def.max_items
                    ),
                });
                continue;
            }
            let Some(entry_obj) = entry.as_object() else {
                problems.push(ManifestIssue {
                    path,
                    reason: "slot item must be an object".to_owned(),
                });
                continue;
            };
            let mut allowed = vec!["id", "target", "title", "icon", "order"];
            if def.file_viewer {
                allowed.push("fileExtensions");
            }
            if let Some(field) = unknown_key(entry_obj, &allowed) {
                problems.push(ManifestIssue {
                    path: format!("{path}.{field}"),
                    reason: format!("unknown field: {field}"),
                });
                continue;
            }
            let local_id = match entry_obj.get("id") {
                Some(Json::String(id)) if is_local_id(id) => id.clone(),
                _ => {
                    problems.push(ManifestIssue {
                        path: format!("{path}.id"),
                        reason: "invalid id".to_owned(),
                    });
                    continue;
                }
            };
            let Some(target_obj) = entry_obj.get("target").and_then(Json::as_object) else {
                problems.push(ManifestIssue {
                    path: format!("{path}.target"),
                    reason: "target must be an object".to_owned(),
                });
                continue;
            };
            if let Some(field) = unknown_key(target_obj, &["view", "command", "surface", "tool"]) {
                problems.push(ManifestIssue {
                    path: format!("{path}.target.{field}"),
                    reason: format!("unknown field: {field}"),
                });
                continue;
            }
            if target_obj.len() != 1 {
                problems.push(ManifestIssue {
                    path: format!("{path}.target"),
                    reason: "target must have exactly one of view, command, surface, tool"
                        .to_owned(),
                });
                continue;
            }
            let (target_kind, target_value) = target_obj.iter().next().expect("one target key");
            let target_id = match (target_kind.as_str(), target_value) {
                ("view" | "command", Json::String(id)) if is_local_id(id) => id.clone(),
                ("surface" | "tool", Json::String(id))
                    if !id.is_empty() && id.chars().count() <= 128 =>
                {
                    id.clone()
                }
                _ => {
                    problems.push(ManifestIssue {
                        path: format!("{path}.target.{target_kind}"),
                        reason: "invalid target id".to_owned(),
                    });
                    continue;
                }
            };
            let title = match entry_obj.get("title") {
                None => None,
                Some(title) => {
                    if let Err(reason) = validate_localized_text(title) {
                        problems.push(ManifestIssue {
                            path: format!("{path}.title"),
                            reason: reason.to_owned(),
                        });
                        continue;
                    }
                    Some(title.clone())
                }
            };
            let icon = match entry_obj.get("icon") {
                None => None,
                Some(Json::String(icon)) if is_icon_name(icon) => Some(icon.clone()),
                Some(_) => {
                    problems.push(ManifestIssue {
                        path: format!("{path}.icon"),
                        reason: "invalid icon name".to_owned(),
                    });
                    continue;
                }
            };
            let order = match entry_obj.get("order") {
                None => 0,
                Some(Json::Number(number)) => match number.as_i64() {
                    Some(value) if (-1000..=1000).contains(&value) => value,
                    _ => {
                        problems.push(ManifestIssue {
                            path: format!("{path}.order"),
                            reason: "order must be an integer between -1000 and 1000".to_owned(),
                        });
                        continue;
                    }
                },
                Some(_) => {
                    problems.push(ManifestIssue {
                        path: format!("{path}.order"),
                        reason: "order must be an integer between -1000 and 1000".to_owned(),
                    });
                    continue;
                }
            };
            let mut file_extensions: Option<Vec<String>> = None;
            if def.file_viewer {
                let Some(exts) = entry_obj.get("fileExtensions") else {
                    problems.push(ManifestIssue {
                        path: format!("{path}.fileExtensions"),
                        reason: "fileExtensions is required for file.viewer".to_owned(),
                    });
                    continue;
                };
                let Some(ext_list) = exts.as_array() else {
                    problems.push(ManifestIssue {
                        path: format!("{path}.fileExtensions"),
                        reason: "fileExtensions must be an array".to_owned(),
                    });
                    continue;
                };
                if ext_list.is_empty() || ext_list.len() > 20 {
                    problems.push(ManifestIssue {
                        path: format!("{path}.fileExtensions"),
                        reason: "fileExtensions must have 1-20 entries".to_owned(),
                    });
                    continue;
                }
                let mut valid = true;
                let mut out: Vec<String> = Vec::new();
                for ext in ext_list {
                    match ext.as_str() {
                        Some(value) if valid_extension_pattern(value) => {
                            let lowered = value.to_ascii_lowercase();
                            if !out.contains(&lowered) {
                                out.push(lowered);
                            }
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                if !valid {
                    problems.push(ManifestIssue {
                        path: format!("{path}.fileExtensions"),
                        reason: "invalid file extension pattern".to_owned(),
                    });
                    continue;
                }
                file_extensions = Some(out);
            }
            if seen_ids.contains(&local_id) {
                problems.push(ManifestIssue {
                    path: format!("{path}.id"),
                    reason: format!("duplicate slot item id: {local_id}"),
                });
                continue;
            }
            seen_ids.push(local_id.clone());
            if !def.targets.contains(&target_kind.as_str()) {
                problems.push(ManifestIssue {
                    path: format!("{path}.target.{target_kind}"),
                    reason: format!("{slot} does not accept a {target_kind} target"),
                });
                continue;
            }
            items.push(ParsedSlotItem {
                slot: slot.clone(),
                path,
                local_id,
                target_kind: target_kind.clone(),
                target_local_id: target_id,
                order,
                icon,
                title,
                file_extensions,
            });
        }
    }
    items
}

/// Resolves a plugin manifest into its static-table entry and (when usable) extension declaration.
pub fn resolve_plugin_manifest(
    source: &PluginSourceInfo,
    manifest_raw: Option<&Json>,
) -> (StaticPlugin, Option<ExtensionDeclaration>) {
    let plugin_id = source.plugin_id.clone();
    let mut entry = StaticPlugin {
        plugin_id: plugin_id.clone(),
        name: source.name.clone(),
        version: source.version.clone().filter(|value| !value.is_empty()),
        extension: None,
        activation: None,
        slot_items: Vec::new(),
        problems: Vec::new(),
        ignored: Vec::new(),
    };
    let Some(raw) = manifest_raw else {
        return (entry, None);
    };
    let Some(raw_object) = raw.as_object() else {
        entry.problems.push(ManifestIssue {
            path: "plugin.json".to_owned(),
            reason: "plugin.json must be a JSON object".to_owned(),
        });
        return (entry, None);
    };
    let mut parsed: Option<ParsedExtension> = None;
    if let Some(extension_raw) = raw_object.get("extension") {
        match validate_extension(extension_raw, EXTENSION_API_VERSION) {
            Ok(extension) => {
                let mut activation_events: Vec<String> = Vec::new();
                let mut push_event = |event: String| {
                    if !activation_events.contains(&event) {
                        activation_events.push(event);
                    }
                };
                if let Some(events) = extension_raw
                    .get("activationEvents")
                    .and_then(Json::as_array)
                {
                    for event in events {
                        if let Some(event) = event.as_str() {
                            push_event(event.to_owned());
                        }
                    }
                }
                for (id, _) in &extension.commands {
                    push_event(format!("onCommand:{id}"));
                }
                for (id, ..) in &extension.views {
                    push_event(format!("onView:{id}"));
                }
                let commands: Vec<StaticCommand> = extension
                    .commands
                    .iter()
                    .map(|(id, title)| StaticCommand {
                        id: format!("{plugin_id}/{id}"),
                        plugin_id: plugin_id.clone(),
                        title: title.clone(),
                    })
                    .collect();
                let views: Vec<StaticView> = extension
                    .views
                    .iter()
                    .map(|(id, title, icon, scope)| StaticView {
                        id: format!("{plugin_id}/{id}"),
                        plugin_id: plugin_id.clone(),
                        title: title.clone(),
                        icon: icon.clone(),
                        scope: scope.clone(),
                    })
                    .collect();
                entry.extension = Some(StaticExtension::Ok {
                    main: extension.main.clone(),
                    activation_events,
                    commands,
                    views,
                    grants: extension.grants.clone(),
                    protocols: extension.protocols.clone(),
                });
                parsed = Some(extension);
            }
            Err(Validation::Invalid { path, reason }) => {
                entry.extension = Some(StaticExtension::Invalid { path, reason });
            }
            Err(Validation::Incompatible { required, reason }) => {
                entry.extension = Some(StaticExtension::Incompatible { required, reason });
            }
        }
    }

    let slots = parse_slots(
        raw_object.get("slots"),
        &mut entry.problems,
        &mut entry.ignored,
    );
    let mut usable_item_ids: Vec<String> = Vec::new();
    for slot_item in slots {
        if matches!(slot_item.target_kind.as_str(), "view" | "command") {
            let declared = match &entry.extension {
                None => Err(format!(
                    "the plugin has no extension for this {}",
                    slot_item.target_kind
                )),
                Some(StaticExtension::Ok {
                    commands, views, ..
                }) => {
                    let found = if slot_item.target_kind == "view" {
                        views.iter().any(|view| {
                            view.id == format!("{plugin_id}/{}", slot_item.target_local_id)
                        })
                    } else {
                        commands.iter().any(|command| {
                            command.id == format!("{plugin_id}/{}", slot_item.target_local_id)
                        })
                    };
                    if found {
                        Ok(())
                    } else {
                        Err(format!(
                            "{} is not declared: {}",
                            slot_item.target_kind, slot_item.target_local_id
                        ))
                    }
                }
                Some(other) => Err(format!("the extension is {}", other.state_name())),
            };
            if let Err(reason) = declared {
                entry.problems.push(ManifestIssue {
                    path: format!("{}.target.{}", slot_item.path, slot_item.target_kind),
                    reason,
                });
                continue;
            }
        }
        usable_item_ids.push(slot_item.local_id.clone());
        let target_id = if matches!(slot_item.target_kind.as_str(), "view" | "command") {
            format!("{plugin_id}/{}", slot_item.target_local_id)
        } else {
            slot_item.target_local_id.clone()
        };
        entry.slot_items.push(StaticSlotItem {
            id: format!("{plugin_id}/{}", slot_item.local_id),
            plugin_id: plugin_id.clone(),
            slot: slot_item.slot,
            order: slot_item.order,
            icon: slot_item.icon,
            title: slot_item.title,
            target: StaticSlotTarget {
                kind: slot_item.target_kind,
                id: target_id,
            },
            file_extensions: slot_item.file_extensions,
        });
    }

    let Some(extension) = parsed else {
        return (entry, None);
    };
    if entry.extension.as_ref().map(|ext| ext.state_name()) != Some("ok") {
        return (entry, None);
    }
    let declaration = ExtensionDeclaration {
        plugin_id,
        version: entry.version.clone(),
        root_path: source.root_path.clone(),
        data_path: source.data_path.clone(),
        main: extension.main.clone(),
        activation_events: entry
            .extension
            .as_ref()
            .map(|ext| match ext {
                StaticExtension::Ok {
                    activation_events, ..
                } => activation_events.clone(),
                _ => Vec::new(),
            })
            .unwrap_or_default(),
        commands: extension
            .commands
            .iter()
            .map(|(id, _)| id.clone())
            .collect(),
        views: extension.views.iter().map(|(id, ..)| id.clone()).collect(),
        slot_items: usable_item_ids,
        grants: extension.grants.clone(),
        granted_grants: Vec::new(),
        protocols: extension.protocols.clone(),
    };
    (entry, Some(declaration))
}

/// Finds a declared view by its global id among usable extensions.
pub fn find_static_view<'a>(
    plugins: &'a [StaticPlugin],
    view_id: &str,
) -> Option<(&'a StaticPlugin, &'a StaticView)> {
    for plugin in plugins {
        if let Some(StaticExtension::Ok { views, .. }) = &plugin.extension {
            if let Some(view) = views.iter().find(|view| view.id == view_id) {
                return Some((plugin, view));
            }
        }
    }
    None
}

/// Finds a static slot item by its global id.
pub fn find_static_slot_item<'a>(
    plugins: &'a [StaticPlugin],
    item_id: &str,
) -> Option<&'a StaticSlotItem> {
    plugins
        .iter()
        .flat_map(|plugin| plugin.slot_items.iter())
        .find(|item| item.id == item_id)
}

/// Serializes the static table envelope `{rev, plugins}`.
pub fn static_table_json(rev: u64, plugins: &[StaticPlugin]) -> Json {
    json!({
        "rev": rev,
        "plugins": plugins,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn web_endpoint_source() -> PluginSourceInfo {
        PluginSourceInfo {
            plugin_id: "web-endpoint@inline".to_owned(),
            name: "web-endpoint".to_owned(),
            version: Some("0.1.0".to_owned()),
            root_path: "/plugins/web-endpoint".to_owned(),
            data_path: Some("/data/web-endpoint".to_owned()),
        }
    }

    fn web_endpoint_manifest() -> Json {
        json!({
            "name": "web-endpoint",
            "version": "0.1.0",
            "description": "Read-only Web sharing endpoint declaration",
            "extension": {
                "engines": { "witcode": "^1.4.0" },
                "activationEvents": ["onAvailable"],
                "grants": ["sessions.read"],
                "contributes": {
                    "web_endpoint": {
                        "id": "web-endpoint.share",
                        "slot": "main.web.readonly",
                        "endpoint": "/share",
                        "cardinality": "one",
                        "scope": "session",
                        "readOnly": true
                    }
                }
            }
        })
    }

    fn resolve(manifest: &Json) -> StaticPlugin {
        resolve_plugin_manifest(&web_endpoint_source(), Some(manifest)).0
    }

    fn expect_invalid(manifest: &Json, path: &str, reason_fragment: &str) {
        match resolve(manifest).extension {
            Some(StaticExtension::Invalid {
                path: actual_path,
                reason,
            }) => {
                assert_eq!(actual_path, path);
                assert!(
                    reason.contains(reason_fragment),
                    "reason {reason:?} did not contain {reason_fragment:?}"
                );
            }
            other => panic!("expected invalid extension, got {other:?}"),
        }
    }

    #[test]
    fn accepts_strict_read_only_web_endpoint_manifest() {
        let manifest = web_endpoint_manifest();
        let (plugin, declaration) =
            resolve_plugin_manifest(&web_endpoint_source(), Some(&manifest));
        assert!(
            plugin.problems.is_empty(),
            "problems: {:?}",
            plugin.problems
        );
        match &plugin.extension {
            Some(StaticExtension::Ok {
                main,
                grants,
                commands,
                views,
                ..
            }) => {
                assert!(main.is_none());
                assert_eq!(grants, &["sessions.read".to_owned()]);
                assert!(commands.is_empty());
                assert!(views.is_empty());
            }
            other => panic!("expected ok extension, got {other:?}"),
        }
        let declaration = declaration.expect("extension declaration");
        assert!(declaration.main.is_none());
        assert_eq!(declaration.grants, vec!["sessions.read".to_owned()]);
    }

    #[test]
    fn accepts_web_endpoint_without_grants() {
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["grants"] = json!([]);
        let plugin = resolve(&manifest);
        assert_eq!(
            plugin.extension.as_ref().map(StaticExtension::state_name),
            Some("ok")
        );
    }

    #[test]
    fn rejects_web_endpoint_when_read_only_is_false() {
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["contributes"]["web_endpoint"]["readOnly"] = json!(false);
        expect_invalid(
            &manifest,
            "extension.contributes.web_endpoint.readOnly",
            "readOnly must be true",
        );
    }

    #[test]
    fn rejects_web_endpoint_endpoint_without_leading_slash() {
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["contributes"]["web_endpoint"]["endpoint"] = json!("share");
        expect_invalid(
            &manifest,
            "extension.contributes.web_endpoint.endpoint",
            "endpoint must start with /",
        );
    }

    #[test]
    fn rejects_web_endpoint_with_main_entry() {
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["main"] = json!("dist/main.js");
        expect_invalid(
            &manifest,
            "extension.main",
            "main is not allowed when contributes.web_endpoint is declared",
        );
    }

    #[test]
    fn rejects_web_endpoint_with_write_or_extra_grants() {
        let cases: [&[&str]; 4] = [
            &["sessions.write"],
            &["sessions.fullAccess"],
            &["notifications"],
            &["sessions.read", "sessions.write"],
        ];
        for grants in cases {
            let mut manifest = web_endpoint_manifest();
            manifest["extension"]["grants"] = json!(grants);
            expect_invalid(
                &manifest,
                "extension.grants",
                "web_endpoint plugins may only declare the sessions.read grant",
            );
        }
    }

    #[test]
    fn rejects_web_endpoint_unknown_field() {
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["contributes"]["web_endpoint"]["execute"] = json!(true);
        expect_invalid(
            &manifest,
            "extension.contributes.web_endpoint.execute",
            "unknown field: execute",
        );
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["contributes"]["web_endpoint"]["writeEndpoint"] = json!("/write");
        expect_invalid(
            &manifest,
            "extension.contributes.web_endpoint.writeEndpoint",
            "unknown field: writeEndpoint",
        );
    }

    #[test]
    fn rejects_web_endpoint_missing_fields() {
        for field in WEB_ENDPOINT_FIELDS {
            let mut manifest = web_endpoint_manifest();
            manifest["extension"]["contributes"]["web_endpoint"]
                .as_object_mut()
                .expect("web_endpoint object")
                .remove(field);
            expect_invalid(
                &manifest,
                &format!("extension.contributes.web_endpoint.{field}"),
                "is required",
            );
        }
    }

    #[test]
    fn rejects_web_endpoint_invalid_field_types_and_values() {
        let cases: [(&str, Json, &str); 13] = [
            ("id", json!("Bad ID"), "invalid id"),
            ("id", json!(7), "invalid id"),
            ("slot", json!("Main.Web.ReadOnly"), "invalid slot"),
            ("slot", json!(""), "invalid slot"),
            ("endpoint", json!(123), "endpoint must start with /"),
            (
                "endpoint",
                json!("/share?token=1"),
                "endpoint must start with /",
            ),
            (
                "endpoint",
                json!("/../escape"),
                "endpoint must start with /",
            ),
            ("endpoint", json!("/share//x"), "endpoint must start with /"),
            ("cardinality", json!("zero"), "cardinality must be"),
            ("cardinality", json!(1), "cardinality must be"),
            ("scope", json!("global"), "scope must be"),
            ("scope", json!(true), "scope must be"),
            ("readOnly", json!("true"), "readOnly must be true"),
        ];
        for (field, value, reason) in cases {
            let mut manifest = web_endpoint_manifest();
            manifest["extension"]["contributes"]["web_endpoint"][field] = value;
            expect_invalid(
                &manifest,
                &format!("extension.contributes.web_endpoint.{field}"),
                reason,
            );
        }
    }

    #[test]
    fn rejects_non_object_web_endpoint() {
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["contributes"]["web_endpoint"] = json!([]);
        expect_invalid(
            &manifest,
            "extension.contributes.web_endpoint",
            "contributes.web_endpoint must be an object",
        );
    }

    #[test]
    fn rejects_legacy_engine_key() {
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["engines"] = json!({ "zcode": "^1.4.0" });
        expect_invalid(
            &manifest,
            "extension.engines.witcode",
            "engines.witcode is required",
        );
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["engines"] = json!({ "witcode": "^1.4.0", "zcode": "^1.4.0" });
        expect_invalid(&manifest, "extension.engines.zcode", "unknown field: zcode");
    }

    #[test]
    fn main_and_write_grants_remain_allowed_without_web_endpoint() {
        let mut manifest = web_endpoint_manifest();
        manifest["extension"]["contributes"] = json!({});
        manifest["extension"]["main"] = json!("dist/main.js");
        manifest["extension"]["grants"] = json!(["sessions.write", "notifications"]);
        let plugin = resolve(&manifest);
        assert_eq!(
            plugin.extension.as_ref().map(StaticExtension::state_name),
            Some("ok")
        );
    }
}
