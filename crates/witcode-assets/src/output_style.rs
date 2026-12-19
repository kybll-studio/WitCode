//! `output-style` service (`IOutputStyleService`), native port of upstream
//! `packages/services/src/output-style/outputStyleService.ts`.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value as Json};
use witcode_rpc::Error;
use witcode_storage::paths::WitcodePaths;

use crate::error::{coded_error, invalid_params, AssetResult};
use crate::util::{
    args_from_value, ensure_dir, locale_compare, path_is_inside, path_to_string, read_json_lossy,
    required_arg, to_wire, value_to_json, void_result, write_json_atomic, write_text_atomic,
};

const DEFAULT_OUTPUT_STYLE: &str = "default";
const SETTINGS_FILE: &str = "settings.json";

// ── Wire types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OutputStyle {
    pub id: String,
    pub name: String,
    pub description: String,
    pub content: String,
    pub is_built_in: bool,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct OutputStyleConfigInput {
    pub name: String,
    pub description: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutputStylesResult {
    pub styles: Vec<OutputStyle>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveStyleResult {
    pub style_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StyleDirectoryResult {
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct OutputStyleServiceOptions {
    pub paths: WitcodePaths,
}

impl OutputStyleServiceOptions {
    pub fn new(paths: WitcodePaths) -> Self {
        Self { paths }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(WitcodePaths::with_base_dir(base_dir))
    }
}

pub struct OutputStyleService {
    paths: WitcodePaths,
}

impl OutputStyleService {
    pub fn new(options: OutputStyleServiceOptions) -> Self {
        Self {
            paths: options.paths,
        }
    }

    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(OutputStyleServiceOptions::with_base_dir(base_dir))
    }

    fn home_dir(&self) -> PathBuf {
        self.paths.agent_user_instructions_home_dir()
    }

    fn styles_dir(&self) -> PathBuf {
        self.home_dir().join(".claude").join("output-styles")
    }

    fn claude_settings_path(&self) -> PathBuf {
        self.home_dir().join(".claude").join(SETTINGS_FILE)
    }

    // ── RPC dispatch ────────────────────────────────────────────────────────

    pub async fn dispatch(
        &self,
        command: &str,
        arg: &witcode_rpc::Value,
    ) -> Result<witcode_rpc::Value, Error> {
        let args = args_from_value(arg);
        match command {
            "listStyles" => to_wire(&self.list_styles()?),
            "addStyle" => {
                let config = parse_config_arg(&args, "addStyle", "config")?;
                self.add_style(config)?;
                Ok(void_result())
            }
            "updateStyle" => {
                let id = parse_id_arg(&args, "updateStyle", "id")?;
                let config = parse_config_arg(&args, "updateStyle", "config")?;
                self.update_style(&id, config)?;
                Ok(void_result())
            }
            "deleteStyle" => {
                let id = parse_id_arg(&args, "deleteStyle", "id")?;
                self.delete_style(&id)?;
                Ok(void_result())
            }
            "getUserStylesDirectory" => to_wire(&self.get_user_styles_directory()?),
            "setActiveStyle" => {
                let style_id = parse_id_arg(&args, "setActiveStyle", "styleId")?;
                self.set_active_style(&style_id)?;
                Ok(void_result())
            }
            "getActiveStyle" => to_wire(&self.get_active_style()),
            other => Err(crate::util::method_not_found(other)),
        }
    }

    // ── Public API ──────────────────────────────────────────────────────────

    pub fn get_active_style(&self) -> ActiveStyleResult {
        let settings = read_json_lossy(&self.claude_settings_path());
        let style_id = settings
            .as_ref()
            .and_then(Json::as_object)
            .and_then(|object| object.get("outputStyle"))
            .and_then(Json::as_str)
            .map(ToOwned::to_owned);
        ActiveStyleResult { style_id }
    }

    pub fn set_active_style(&self, style_id: &str) -> AssetResult<()> {
        let settings_path = self.claude_settings_path();
        ensure_dir(&self.home_dir().join(".claude"))?;
        let mut settings: Map<String, Json> = match read_json_lossy(&settings_path) {
            Some(Json::Object(map)) => map,
            _ => Map::new(),
        };
        settings.insert("outputStyle".to_owned(), Json::String(style_id.to_owned()));
        write_json_atomic(&settings_path, &Json::Object(settings))
    }

    pub fn list_styles(&self) -> AssetResult<OutputStylesResult> {
        let styles_dir = self.styles_dir();
        let active_style_id = self
            .get_active_style()
            .style_id
            .unwrap_or_else(|| DEFAULT_OUTPUT_STYLE.to_owned());
        let mut custom_styles: Vec<OutputStyle> = Vec::new();

        if let Ok(read_dir) = std::fs::read_dir(&styles_dir) {
            let mut entries: Vec<_> = read_dir.flatten().collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if !file_type.is_file() {
                    continue;
                }
                let entry_name = entry.file_name().to_string_lossy().into_owned();
                if !entry_name.ends_with(".md") {
                    continue;
                }
                let file_path = entry.path();
                let Ok(content) = std::fs::read_to_string(&file_path) else {
                    continue;
                };
                let (name, description) = parse_markdown_style(&content, Some(&entry_name));
                let style_id = format!("custom-{}", entry_name.replacen(".md", "", 1));
                custom_styles.push(OutputStyle {
                    id: style_id.clone(),
                    name,
                    description,
                    content,
                    is_built_in: false,
                    enabled: style_id == active_style_id,
                    file_path: Some(path_to_string(&file_path)),
                });
            }
        }
        custom_styles.sort_by(|left, right| locale_compare(&left.name, &right.name));

        let mut styles: Vec<OutputStyle> = built_in_styles()
            .into_iter()
            .map(|mut style| {
                style.enabled = style.id == active_style_id;
                style
            })
            .collect();
        styles.extend(custom_styles);
        Ok(OutputStylesResult { styles })
    }

    pub fn add_style(&self, config: OutputStyleConfigInput) -> AssetResult<()> {
        let styles_dir = self.styles_dir();
        ensure_dir(&styles_dir)?;
        let filename = format!("{}.md", style_file_stem(&config.name)?);
        let file_path = safe_style_path(&styles_dir, &filename, "addStyle")?;
        let content = format_style_content(&config);
        write_text_atomic(&file_path, &content)
    }

    pub fn update_style(&self, id: &str, config: OutputStyleConfigInput) -> AssetResult<()> {
        let styles_dir = self.styles_dir();
        if !styles_dir.is_dir() {
            return Err(coded_error(
                "ENOENT",
                format!(
                    "ENOENT: no such file or directory, open '{}'",
                    path_to_string(&styles_dir.join(format!("{}.md", base_style_id(id))))
                ),
            ));
        }
        let filename = format!("{}.md", base_style_id(id));
        let file_path = safe_style_path(&styles_dir, &filename, "updateStyle")?;
        let content = format_style_content(&config);
        write_text_atomic(&file_path, &content)
    }

    pub fn delete_style(&self, id: &str) -> AssetResult<()> {
        let styles_dir = self.styles_dir();
        let filename = format!("{}.md", base_style_id(id));
        let file_path = safe_style_path(&styles_dir, &filename, "deleteStyle")?;
        match std::fs::remove_file(&file_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(crate::error::from_io(error, "unlink", &file_path)),
        }
    }

    pub fn get_user_styles_directory(&self) -> AssetResult<StyleDirectoryResult> {
        let styles_dir = self.styles_dir();
        let _ = std::fs::create_dir_all(&styles_dir);
        Ok(StyleDirectoryResult {
            path: path_to_string(&styles_dir),
        })
    }
}

fn built_in_styles() -> Vec<OutputStyle> {
    vec![
        OutputStyle {
            id: "default".to_owned(),
            name: "Default".to_owned(),
            description: "Completes coding tasks efficiently and provides concise responses"
                .to_owned(),
            content: String::new(),
            is_built_in: true,
            enabled: false,
            file_path: None,
        },
        OutputStyle {
            id: "explanatory".to_owned(),
            name: "Explanatory".to_owned(),
            description: "Explains implementation choices and codebase patterns".to_owned(),
            content: String::new(),
            is_built_in: true,
            enabled: false,
            file_path: None,
        },
        OutputStyle {
            id: "learning".to_owned(),
            name: "Learning".to_owned(),
            description: "Pauses and asks you to write small pieces of code for hands-on practice"
                .to_owned(),
            content: String::new(),
            is_built_in: true,
            enabled: false,
            file_path: None,
        },
    ]
}

fn parse_markdown_style(content: &str, filename: Option<&str>) -> (String, String) {
    let mut name = String::new();
    let mut description = String::new();
    for line in content.lines() {
        if name.is_empty() {
            if let Some(rest) = line.strip_prefix("name:") {
                if !rest.is_empty() {
                    name = rest.trim().to_owned();
                }
            }
        }
        if description.is_empty() {
            if let Some(rest) = line.strip_prefix("description:") {
                if !rest.is_empty() {
                    description = rest.trim().to_owned();
                }
            }
        }
    }
    if name.is_empty() {
        if let Some(filename) = filename {
            name = filename.replacen(".md", "", 1);
        }
    }
    if name.is_empty() {
        name = "Custom Style".to_owned();
    }
    (name, description)
}

fn style_file_stem(name: &str) -> AssetResult<String> {
    let mut stem = String::new();
    let mut in_whitespace = false;
    for ch in name.to_lowercase().chars() {
        if ch.is_whitespace() {
            if !in_whitespace {
                stem.push('-');
                in_whitespace = true;
            }
        } else {
            stem.push(ch);
            in_whitespace = false;
        }
    }
    if stem.is_empty() || stem.contains('/') || stem.contains('\\') || stem.contains("..") {
        return Err(invalid_params("addStyle", "Invalid output style name"));
    }
    Ok(stem)
}

fn base_style_id(id: &str) -> &str {
    id.strip_prefix("custom-").unwrap_or(id)
}

fn safe_style_path(styles_dir: &Path, filename: &str, method: &str) -> AssetResult<PathBuf> {
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
    {
        return Err(invalid_params(method, "Invalid output style id"));
    }
    let file_path = styles_dir.join(filename);
    if !path_is_inside(styles_dir, &file_path) {
        return Err(invalid_params(method, "Invalid output style id"));
    }
    Ok(file_path)
}

fn format_style_content(config: &OutputStyleConfigInput) -> String {
    format!(
        "name: {}\ndescription: {}\n\n{}",
        config.name, config.description, config.content
    )
}

fn parse_config_object(json: &Json, method: &str) -> AssetResult<OutputStyleConfigInput> {
    let config = json
        .get("config")
        .ok_or_else(|| invalid_params(method, "missing required field 'config'"))?;
    if !config.is_object() {
        return Err(invalid_params(method, "config must be an object"));
    }
    let require = |key: &str| -> AssetResult<String> {
        match config.get(key) {
            Some(Json::String(text)) => Ok(text.clone()),
            Some(_) => Err(invalid_params(
                method,
                format!("field '{key}' must be a string"),
            )),
            None => Err(invalid_params(
                method,
                format!("missing required field '{key}'"),
            )),
        }
    };
    Ok(OutputStyleConfigInput {
        name: require("name")?,
        description: require("description")?,
        content: require("content")?,
    })
}

fn parse_config_arg(
    args: &[&witcode_rpc::Value],
    method: &str,
    _name: &str,
) -> AssetResult<OutputStyleConfigInput> {
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    parse_config_object(&json, method)
}

fn parse_id_arg(args: &[&witcode_rpc::Value], method: &str, key: &str) -> AssetResult<String> {
    let arg = required_arg(args, 0, "params")?;
    let json = value_to_json(arg);
    if !json.is_object() {
        return Err(invalid_params(method, "params must be an object"));
    }
    match json.get(key) {
        Some(Json::String(text)) => Ok(text.clone()),
        Some(_) => Err(invalid_params(
            method,
            format!("field '{key}' must be a string"),
        )),
        None => Err(invalid_params(
            method,
            format!("missing required field '{key}'"),
        )),
    }
}
