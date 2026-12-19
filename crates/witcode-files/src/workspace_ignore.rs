//! Workspace file search ignore rules (`.witcodeignore`), mirroring upstream
//! `workspaceFileIgnore.ts` including the section markers and template text.
//!
//! Pattern matching uses the `ignore` crate (gitignore spec). Upstream uses the
//! npm `ignore` package; both implement gitignore semantics. As with upstream,
//! the `.witcodeignore` file is never auto-created: when absent, rules are built
//! in memory from `.gitignore` plus the built-in defaults.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use uuid::Uuid;
use witcode_rpc::Error;

use crate::error::{io_error, plain_error};

pub const WORKSPACE_FILE_SEARCH_IGNORE_FILE_NAME: &str = ".witcodeignore";
const GITIGNORE_FILE_NAME: &str = ".gitignore";

pub const WORKSPACE_FILE_SEARCH_IGNORE_SYNC_MARKER: &str =
    "# ===== ↑ 以上同步自 .gitignore（「从 .gitignore 同步」只重写以上部分）=====";
pub const WORKSPACE_FILE_SEARCH_IGNORE_DEFAULTS_MARKER: &str =
    "# ----- ↑ 以上为 WitCode 默认排除规则（自定义规则请写在本行下方，不会被同步/恢复改动）-----";
const CUSTOM_SECTION_HINT: &str = "# 自定义规则写在下方（本行提示可删除）";

const BUILTIN_IGNORE_LINES: &[&str] = &[
    ".git/",
    ".hg/",
    ".svn/",
    "node_modules/",
    "bower_components/",
    "jspm_packages/",
    "__pycache__/",
    "site-packages/",
    "venv/",
    "coverage/",
    "htmlcov/",
    "lcov-report/",
    "cmakefiles/",
    "cmake-build-*/",
    "bazel-*/",
    "pods/",
    "deriveddata/",
    "storybook-static/",
    "playwright-report/",
    "test-results/",
    "allure-results/",
    "allure-report/",
    "cdk.out/",
    "*.egg-info/",
    "*.dist-info/",
    "eggs/",
    "pip-wheel-metadata/",
    "wheels/",
];

const TEMPLATE_HEADER: &[&str] = &[
    "# WitCode 工作区文件搜索忽略规则（.witcodeignore）",
    "# 语法与 .gitignore 一致，只影响 WitCode 的 @ 文件候选 / Command Center / 文件树搜索，",
    "# 不影响文件树浏览、上传或 Agent 文件访问。",
    "# 修改 .gitignore 不会自动同步到本文件；可在设置页「从 .gitignore 同步」。",
    "",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceFileSearchIgnoreSource {
    File,
    Template,
}

impl WorkspaceFileSearchIgnoreSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Template => "template",
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkspaceFileSearchIgnoreContent {
    pub content: String,
    pub source: WorkspaceFileSearchIgnoreSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceFileSearchIgnoreTransform {
    SyncGitignore,
    ResetDefaults,
}

impl WorkspaceFileSearchIgnoreTransform {
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "sync-gitignore" => Ok(Self::SyncGitignore),
            "reset-defaults" => Ok(Self::ResetDefaults),
            other => Err(plain_error(format!(
                "Unsupported workspace file search ignore transform: {other}"
            ))),
        }
    }
}

/// Gitignore matcher plus the source it was loaded from.
pub struct WorkspaceIgnoreRules {
    matcher: Gitignore,
}

impl WorkspaceIgnoreRules {
    /// Checks whether a POSIX relative path is ignored. Directories are matched
    /// with `is_dir = true` (equivalent to upstream passing `path + "/"`).
    pub fn is_ignored(&self, relative_path: &str, is_directory: bool) -> bool {
        self.matcher
            .matched(Path::new(relative_path), is_directory)
            .is_ignore()
    }
}

fn build_builtin_defaults_section(gitignore_content: Option<&str>) -> String {
    let Some(gitignore_content) = gitignore_content else {
        return BUILTIN_IGNORE_LINES.join("\n");
    };
    let mut declared = std::collections::HashSet::new();
    for raw_line in gitignore_content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
    {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        declared.insert(line.to_owned());
        declared.insert(line.strip_suffix('/').unwrap_or(line).to_owned());
    }
    let deduped: Vec<&str> = BUILTIN_IGNORE_LINES
        .iter()
        .copied()
        .filter(|line| {
            let bare = line.strip_suffix('/').unwrap_or(line);
            !declared.contains(*line) && !declared.contains(bare)
        })
        .collect();
    deduped.join("\n")
}

fn gitignore_section(gitignore_content: Option<&str>) -> String {
    match gitignore_content {
        Some(content) if !content.trim().is_empty() => {
            if content.ends_with('\n') {
                content.to_owned()
            } else {
                format!("{content}\n")
            }
        }
        _ => format!("{}\n", TEMPLATE_HEADER.join("\n")),
    }
}

/// Builds the initial `.witcodeignore` content: `.gitignore` copy + section markers
/// + built-in defaults + custom section hint.
pub fn build_workspace_file_search_ignore_template(gitignore_content: Option<&str>) -> String {
    let gitignore = gitignore_section(gitignore_content);
    let defaults = build_builtin_defaults_section(gitignore_content);
    [
        gitignore.as_str(),
        WORKSPACE_FILE_SEARCH_IGNORE_SYNC_MARKER,
        defaults.as_str(),
        WORKSPACE_FILE_SEARCH_IGNORE_DEFAULTS_MARKER,
        CUSTOM_SECTION_HINT,
        "",
    ]
    .join("\n")
}

struct SplitSections {
    gitignore_section: String,
    defaults_section: String,
    custom_section: String,
}

fn split_sections(content: &str) -> Option<SplitSections> {
    let lines: Vec<&str> = content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let sync_index = lines
        .iter()
        .position(|line| line.trim() == WORKSPACE_FILE_SEARCH_IGNORE_SYNC_MARKER)?;
    let defaults_index = lines
        .iter()
        .position(|line| line.trim() == WORKSPACE_FILE_SEARCH_IGNORE_DEFAULTS_MARKER)?;
    if defaults_index <= sync_index {
        return None;
    }
    Some(SplitSections {
        gitignore_section: lines[..sync_index].join("\n"),
        defaults_section: lines[sync_index + 1..defaults_index]
            .join("\n")
            .trim()
            .to_owned(),
        custom_section: lines[defaults_index + 1..]
            .join("\n")
            .trim_start_matches('\n')
            .to_owned(),
    })
}

fn join_with_single_trailing_newline(parts: &[&str]) -> String {
    let joined = parts.join("\n");
    let trimmed = joined.trim_end_matches('\n');
    format!("{trimmed}\n")
}

/// "从 .gitignore 同步": rewrites only the section above the sync marker.
pub fn sync_workspace_file_search_ignore_from_gitignore(
    current_content: &str,
    gitignore_content: Option<&str>,
) -> String {
    let Some(sections) = split_sections(current_content) else {
        return build_workspace_file_search_ignore_template(gitignore_content);
    };
    let gitignore = gitignore_section(gitignore_content);
    join_with_single_trailing_newline(&[
        gitignore.as_str(),
        WORKSPACE_FILE_SEARCH_IGNORE_SYNC_MARKER,
        sections.defaults_section.as_str(),
        WORKSPACE_FILE_SEARCH_IGNORE_DEFAULTS_MARKER,
        sections.custom_section.as_str(),
    ])
}

/// "恢复默认规则": resets only the built-in defaults section.
pub fn reset_workspace_file_search_ignore_defaults(
    current_content: &str,
    gitignore_content: Option<&str>,
) -> String {
    let Some(sections) = split_sections(current_content) else {
        return build_workspace_file_search_ignore_template(gitignore_content);
    };
    let defaults = build_builtin_defaults_section(Some(&sections.gitignore_section));
    join_with_single_trailing_newline(&[
        sections.gitignore_section.as_str(),
        WORKSPACE_FILE_SEARCH_IGNORE_SYNC_MARKER,
        defaults.as_str(),
        WORKSPACE_FILE_SEARCH_IGNORE_DEFAULTS_MARKER,
        sections.custom_section.as_str(),
    ])
}

fn build_ignore_matcher(content: &str) -> Gitignore {
    let mut builder = GitignoreBuilder::new("");
    #[cfg(any(windows, target_os = "macos"))]
    let _ = builder.case_insensitive(true);
    for (index, raw_line) in content.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line = if index == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        if let Err(error) = builder.add_line(None, line) {
            tracing::warn!("[workspace-file-ignore] ignoring invalid pattern line: {error}");
        }
    }
    builder.build().unwrap_or_else(|error| {
        tracing::warn!("[workspace-file-ignore] failed to build ignore matcher: {error}");
        GitignoreBuilder::new("")
            .build()
            .unwrap_or_else(|_| unreachable!())
    })
}

fn read_optional_file(path: &Path) -> std::io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn ignore_file_path(root_path: &str) -> PathBuf {
    Path::new(root_path).join(WORKSPACE_FILE_SEARCH_IGNORE_FILE_NAME)
}

fn gitignore_file_path(root_path: &str) -> PathBuf {
    Path::new(root_path).join(GITIGNORE_FILE_NAME)
}

/// Loads rules for workspace scanning. Never fails: falls back to `.gitignore`,
/// then to the built-in default template, without writing anything to disk.
pub fn load_workspace_file_search_ignore_rules(root_path: &str) -> WorkspaceIgnoreRules {
    let ignore_path = ignore_file_path(root_path);
    match read_optional_file(&ignore_path) {
        Ok(Some(existing)) => WorkspaceIgnoreRules {
            matcher: build_ignore_matcher(&existing),
        },
        Ok(None) => {
            let gitignore = read_optional_file(&gitignore_file_path(root_path))
                .ok()
                .flatten();
            let initial = build_workspace_file_search_ignore_template(gitignore.as_deref());
            WorkspaceIgnoreRules {
                matcher: build_ignore_matcher(&initial),
            }
        }
        Err(error) => {
            tracing::warn!(
                "[workspace-file-ignore] failed to read {WORKSPACE_FILE_SEARCH_IGNORE_FILE_NAME}, degrading: {error}"
            );
            let gitignore = read_optional_file(&gitignore_file_path(root_path))
                .ok()
                .flatten();
            match gitignore {
                Some(content) => WorkspaceIgnoreRules {
                    matcher: build_ignore_matcher(&content),
                },
                None => {
                    let template = build_workspace_file_search_ignore_template(None);
                    WorkspaceIgnoreRules {
                        matcher: build_ignore_matcher(&template),
                    }
                }
            }
        }
    }
}

/// Settings read: returns existing file or the initial template preview (not written).
pub fn read_workspace_file_search_ignore(
    root_path: &str,
) -> Result<WorkspaceFileSearchIgnoreContent, Error> {
    let ignore_path = ignore_file_path(root_path);
    let ignore_display = ignore_path.to_string_lossy().into_owned();
    let existing = read_optional_file(&ignore_path)
        .map_err(|error| io_error(&error, "open", &ignore_display))?;
    if let Some(content) = existing {
        return Ok(WorkspaceFileSearchIgnoreContent {
            content,
            source: WorkspaceFileSearchIgnoreSource::File,
        });
    }
    let gitignore = read_optional_file(&gitignore_file_path(root_path))
        .ok()
        .flatten();
    Ok(WorkspaceFileSearchIgnoreContent {
        content: build_workspace_file_search_ignore_template(gitignore.as_deref()),
        source: WorkspaceFileSearchIgnoreSource::Template,
    })
}

/// Settings transform: computes new content without writing to disk.
pub fn transform_workspace_file_search_ignore(
    root_path: &str,
    transform: WorkspaceFileSearchIgnoreTransform,
) -> Result<String, Error> {
    let ignore_path = ignore_file_path(root_path);
    let existing = read_optional_file(&ignore_path).ok().flatten();
    let gitignore = read_optional_file(&gitignore_file_path(root_path))
        .ok()
        .flatten();
    let current = existing
        .unwrap_or_else(|| build_workspace_file_search_ignore_template(gitignore.as_deref()));
    Ok(match transform {
        WorkspaceFileSearchIgnoreTransform::SyncGitignore => {
            sync_workspace_file_search_ignore_from_gitignore(&current, gitignore.as_deref())
        }
        WorkspaceFileSearchIgnoreTransform::ResetDefaults => {
            reset_workspace_file_search_ignore_defaults(&current, gitignore.as_deref())
        }
    })
}

fn atomic_write_ignore_file(path: &Path, content: &str) -> Result<(), Error> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| WORKSPACE_FILE_SEARCH_IGNORE_FILE_NAME.to_owned());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let temp_path = directory.join(format!(
        ".{file_name}.{}.{}.{}.tmp",
        std::process::id(),
        now,
        Uuid::new_v4().simple()
    ));
    let temp_display = temp_path.to_string_lossy().into_owned();

    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o644);
        }
        let mut file = options.open(&temp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)
    })();

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(io_error(&error, "rename", &temp_display));
    }
    Ok(())
}

/// Settings save: atomically replaces `.witcodeignore` in the workspace root.
pub fn write_workspace_file_search_ignore(root_path: &str, content: &str) -> Result<(), Error> {
    let ignore_path = ignore_file_path(root_path);
    atomic_write_ignore_file(&ignore_path, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_matches_upstream_layout() {
        let template = build_workspace_file_search_ignore_template(None);
        assert!(template.starts_with(TEMPLATE_HEADER.join("\n").as_str()));
        assert!(template.contains("\n\n# ===== ↑ 以上同步自 .gitignore"));
        assert!(template.contains(WORKSPACE_FILE_SEARCH_IGNORE_DEFAULTS_MARKER));
        assert!(template.ends_with(&format!("{CUSTOM_SECTION_HINT}\n")));
        // Header block ends with a blank line before the sync marker.
        let header = TEMPLATE_HEADER.join("\n");
        assert!(template.starts_with(&format!("{header}\n\n")));
    }

    #[test]
    fn template_dedupes_defaults_declared_in_gitignore() {
        let template =
            build_workspace_file_search_ignore_template(Some("node_modules\n/build/\n*.log"));
        assert!(template.starts_with("node_modules\n/build/\n*.log\n\n"));
        let defaults_start = template
            .find(WORKSPACE_FILE_SEARCH_IGNORE_SYNC_MARKER)
            .unwrap();
        let defaults_end = template
            .find(WORKSPACE_FILE_SEARCH_IGNORE_DEFAULTS_MARKER)
            .unwrap();
        let defaults = &template[defaults_start..defaults_end];
        assert!(!defaults.contains("\nnode_modules/"));
        assert!(defaults.contains("bower_components/"));
        assert!(defaults.contains("cmake-build-*/"));
    }

    #[test]
    fn sync_preserves_defaults_and_custom_sections() {
        let initial = build_workspace_file_search_ignore_template(Some("old/\n"));
        let edited = initial.replace(
            CUSTOM_SECTION_HINT,
            &format!("{CUSTOM_SECTION_HINT}\ncustom-dir/\n"),
        );
        let synced = sync_workspace_file_search_ignore_from_gitignore(&edited, Some("new/\n"));
        assert!(synced.starts_with("new/\n\n"));
        assert!(synced.contains("node_modules/"));
        assert!(synced.contains("custom-dir/\n"));
        assert!(synced.ends_with('\n'));
        assert!(!synced.ends_with("\n\n"));
        assert!(!synced.contains("old/"));
    }

    #[test]
    fn reset_defaults_preserves_custom_and_gitignore_section() {
        let initial = build_workspace_file_search_ignore_template(Some("node_modules/\n"));
        let edited = initial.replace("bower_components/\n", "custom/\n");
        let reset = reset_workspace_file_search_ignore_defaults(&edited, Some("ignored/\n"));
        assert!(reset.starts_with("node_modules/\n"));
        assert!(reset.contains("bower_components/\n"));
        assert!(!reset.contains("\ncustom/\n"));
    }

    #[test]
    fn matcher_handles_simple_gitignore_rules() {
        let matcher = build_ignore_matcher("node_modules/\n*.log\n!keep.log\n/root-only.txt\n");
        assert!(matcher.matched(Path::new("node_modules"), true).is_ignore());
        assert!(matcher.matched(Path::new("a/b.log"), false).is_ignore());
        assert!(!matcher.matched(Path::new("a/keep.log"), false).is_ignore());
        assert!(matcher
            .matched(Path::new("root-only.txt"), false)
            .is_ignore());
        assert!(!matcher
            .matched(Path::new("sub/root-only.txt"), false)
            .is_ignore());
    }
}
