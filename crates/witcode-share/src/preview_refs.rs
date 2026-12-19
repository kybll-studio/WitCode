//! Assistant preview file references and artifact candidates (port of
//! `packages/shared/src/conversation-preview-artifacts.ts`).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value as Json;

pub const PREVIEW_CARD_CANDIDATE_LIMIT: usize = 15;
pub const PREVIEW_CARD_VISIBLE_LIMIT: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewFileType {
    pub extensions: &'static [&'static str],
    pub kind: &'static str,
    pub mime_type: &'static str,
    pub artifact_type: &'static str,
}

const PREVIEW_FILE_TYPES: &[PreviewFileType] = &[
    PreviewFileType {
        extensions: &[".md"],
        kind: "markdown",
        mime_type: "text/markdown",
        artifact_type: "md",
    },
    PreviewFileType {
        extensions: &[".html", ".htm"],
        kind: "html",
        mime_type: "text/html",
        artifact_type: "html",
    },
    PreviewFileType {
        extensions: &[".docx"],
        kind: "docx",
        mime_type: "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        artifact_type: "docx",
    },
    PreviewFileType {
        extensions: &[".xlsx"],
        kind: "xlsx",
        mime_type: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        artifact_type: "xlsx",
    },
    PreviewFileType {
        extensions: &[".pptx"],
        kind: "pptx",
        mime_type: "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        artifact_type: "pptx",
    },
    PreviewFileType {
        extensions: &[".pdf"],
        kind: "pdf",
        mime_type: "application/pdf",
        artifact_type: "pdf",
    },
    PreviewFileType {
        extensions: &[".mp4"],
        kind: "video",
        mime_type: "video/mp4",
        artifact_type: "video",
    },
    PreviewFileType {
        extensions: &[".mov"],
        kind: "video",
        mime_type: "video/quicktime",
        artifact_type: "video",
    },
    PreviewFileType {
        extensions: &[".webm"],
        kind: "video",
        mime_type: "video/webm",
        artifact_type: "video",
    },
    PreviewFileType {
        extensions: &[".m4v"],
        kind: "video",
        mime_type: "video/x-m4v",
        artifact_type: "video",
    },
    PreviewFileType {
        extensions: &[".mp3"],
        kind: "audio",
        mime_type: "audio/mpeg",
        artifact_type: "audio",
    },
    PreviewFileType {
        extensions: &[".wav"],
        kind: "audio",
        mime_type: "audio/wav",
        artifact_type: "audio",
    },
    PreviewFileType {
        extensions: &[".m4a"],
        kind: "audio",
        mime_type: "audio/mp4",
        artifact_type: "audio",
    },
    PreviewFileType {
        extensions: &[".ogg"],
        kind: "audio",
        mime_type: "audio/ogg",
        artifact_type: "audio",
    },
    PreviewFileType {
        extensions: &[".opus"],
        kind: "audio",
        mime_type: "audio/opus",
        artifact_type: "audio",
    },
    PreviewFileType {
        extensions: &[".flac"],
        kind: "audio",
        mime_type: "audio/flac",
        artifact_type: "audio",
    },
    PreviewFileType {
        extensions: &[".weba"],
        kind: "audio",
        mime_type: "audio/webm",
        artifact_type: "audio",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewFileReference {
    pub start: usize,
    pub end: usize,
    pub kind: String,
    pub path: String,
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewFileChange {
    pub path: String,
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewArtifactCandidate {
    pub artifact_type: String,
    pub display_name: String,
    pub mime_type: String,
    pub preview_kind: String,
    pub product_turn_id: String,
    pub source_kind: &'static str,
    pub source_ref: String,
    pub requires_file_changes: bool,
}

fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

fn clean_path(path: &str) -> String {
    let trimmed = path.trim();
    let stripped = trimmed.trim_end_matches([
        '.', ',', ';', '!', '?', '，', '。', '！', '？', '；', '：', '、',
    ]);
    let suffix = Regex::new(r":\d+(?::\d+)?$").expect("valid regex");
    suffix.replace(stripped, "").into_owned()
}

fn decode_percent_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut output: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &path[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                output.push(byte);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(output).unwrap_or_else(|_| path.to_owned())
}

fn parse_file_url_path(value: &str) -> Option<String> {
    let parsed = url::Url::parse(value).ok()?;
    if parsed.scheme() != "file" {
        return None;
    }
    let pathname = decode_percent_path(parsed.path());
    if pathname.len() >= 4
        && pathname.starts_with('/')
        && pathname.as_bytes()[1].is_ascii_alphabetic()
        && pathname.as_bytes()[2] == b':'
        && pathname.as_bytes()[3] == b'/'
    {
        return Some(pathname[1..].to_owned());
    }
    if let Some(host) = parsed.host_str() {
        if !host.is_empty() && host != "localhost" {
            return Some(format!("//{host}{pathname}"));
        }
    }
    Some(pathname)
}

fn is_absolute_preview_path(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with("\\\\")
        || (path.len() >= 3
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':'
            && matches!(path.as_bytes()[2], b'/' | b'\\'))
}

fn normalize_relative_path(path: &str) -> Option<String> {
    let mut segments: Vec<&str> = Vec::new();
    let normalized = normalize_slashes(path);
    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    Some(segments.join("/"))
}

fn normalize_absolute_path(path: &str) -> String {
    let normalized = normalize_slashes(path);
    let collapsed = Regex::new(r"/{2,}")
        .expect("valid regex")
        .replace_all(&normalized, "/");
    let prefix = if collapsed.starts_with('/') { "/" } else { "" };
    let mut segments: Vec<&str> = Vec::new();
    for segment in collapsed.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    format!("{prefix}{}", segments.join("/"))
}

pub fn resolve_conversation_preview_path(workspace_path: &str, raw_path: &str) -> Option<String> {
    let cleaned = clean_path(raw_path);
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.starts_with("~/") || cleaned.starts_with("~\\") {
        return None;
    }
    let file_path = if cleaned.len() >= 7 && cleaned[..7].eq_ignore_ascii_case("file://") {
        parse_file_url_path(&cleaned)?
    } else {
        cleaned
    };
    if is_absolute_preview_path(&file_path) {
        return Some(normalize_absolute_path(&file_path));
    }
    let relative = normalize_relative_path(&file_path)?;
    let workspace = normalize_absolute_path(workspace_path);
    let workspace = workspace.trim_end_matches('/');
    if relative.is_empty() {
        Some(workspace.to_owned())
    } else {
        Some(format!("{workspace}/{relative}"))
    }
}

/// Returns the preview file type definition for a path (longest matching extension).
pub fn get_conversation_preview_file_type(path: &str) -> Option<&'static PreviewFileType> {
    let normalized = clean_path(path).to_ascii_lowercase();
    PREVIEW_FILE_TYPES.iter().find(|definition| {
        definition
            .extensions
            .iter()
            .any(|extension| normalized.ends_with(extension))
    })
}

fn path_leaf(path: &str) -> String {
    let normalized = normalize_slashes(path);
    let trimmed = normalized.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(path).to_owned()
}

fn is_inside_workspace(path: &str, workspace_path: &str) -> bool {
    let normalized_path = normalize_absolute_path(path);
    let normalized_path = normalized_path.trim_end_matches('/');
    let normalized_workspace = normalize_absolute_path(workspace_path);
    let normalized_workspace = normalized_workspace.trim_end_matches('/');
    normalized_path == normalized_workspace
        || normalized_path.starts_with(&format!("{normalized_workspace}/"))
}

fn ranges_overlap(start: usize, end: usize, ranges: &[(usize, usize)]) -> bool {
    ranges
        .iter()
        .any(|(range_start, range_end)| start < *range_end && end > *range_start)
}

fn read_directive_parameter(parameters: &str, name: &str) -> Option<String> {
    let pattern = format!(r#"(?i){name}\s*=\s*["']([^"']+)["']"#);
    let regex = Regex::new(&pattern).ok()?;
    let caps = regex.captures(parameters)?;
    let value = caps.get(1)?.as_str().trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn regex_cell() -> &'static Regexes {
    static REGEXES: OnceLock<Regexes> = OnceLock::new();
    REGEXES.get_or_init(Regexes::new)
}

struct Regexes {
    citation: Regex,
    markdown_link: Regex,
    file_url: Regex,
    delimited_backtick: Regex,
    delimited_double: Regex,
    delimited_single: Regex,
    file_path: Regex,
}

impl Regexes {
    fn new() -> Self {
        let extensions =
            "md|html?|docx|xlsx|pptx|pdf|mp4|mov|webm|m4v|mp3|wav|m4a|ogg|opus|flac|weba";
        Self {
            citation: Regex::new(r"(?i):{1,2}witcode-file-citation\{([^}]*)\}").expect("valid regex"),
            markdown_link: Regex::new(r"\[([^\]\n]*)\]\(([^)\n]+)\)").expect("valid regex"),
            file_url: Regex::new(r#"(?i)\bfile://[^\s<>()\]`"'*，。！？；：、]+"#).expect("valid regex"),
            delimited_backtick: Regex::new(&format!(
                r"`([^`\r\n]+?\.(?:{extensions})(?::\d+(?::\d+)?)?)`"
            ))
            .expect("valid regex"),
            delimited_double: Regex::new(&format!(
                r#""([^"\r\n]+?\.(?:{extensions})(?::\d+(?::\d+)?)?)""#
            ))
            .expect("valid regex"),
            delimited_single: Regex::new(&format!(
                r"'([^'\r\n]+?\.(?:{extensions})(?::\d+(?::\d+)?)?)'"
            ))
            .expect("valid regex"),
            file_path: Regex::new(&format!(
                r#"(?:^|[\s("'`,.;:!?，。！？；：、])((?:(?:\.{{1,2}}[\\/]|[a-zA-Z]:[\\/]|/|[\p{{L}}\p{{N}}\p{{M}}\p{{S}}_.@()-]+[\\/])[\p{{L}}\p{{N}}\p{{M}}\p{{S}}_.@() -]+?(?:[\\/][\p{{L}}\p{{N}}\p{{M}}\p{{S}}_.@() -]+?)*|[\p{{L}}\p{{N}}\p{{M}}\p{{S}}_.@()-]+)\.(?:{extensions})(?::\d+(?::\d+)?)?)"#
            ))
            .expect("valid regex"),
        }
    }
}

fn push_reference(
    references: &mut Vec<PreviewFileReference>,
    workspace_path: &str,
    raw: &str,
    start: usize,
    end: usize,
) {
    let Some(path) = resolve_conversation_preview_path(workspace_path, raw) else {
        return;
    };
    let Some(definition) = get_conversation_preview_file_type(&path) else {
        return;
    };
    references.push(PreviewFileReference {
        start,
        end,
        kind: definition.kind.to_owned(),
        path,
        raw: raw.to_owned(),
    });
}

/// Extracts file references mentioned in assistant text (citations, markdown
/// links, file URLs, quoted paths and plain text paths).
pub fn extract_conversation_preview_file_references(
    content: &str,
    workspace_path: &str,
) -> Vec<PreviewFileReference> {
    if content.trim().is_empty() {
        return Vec::new();
    }
    let regexes = regex_cell();
    let mut references: Vec<PreviewFileReference> = Vec::new();
    let mut protected: Vec<(usize, usize)> = Vec::new();

    for caps in regexes.citation.captures_iter(content) {
        let Some(full) = caps.get(0) else { continue };
        let start = full.start();
        let end = full.end();
        protected.push((start, end));
        let parameters = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let Some(raw_path) = read_directive_parameter(parameters, "path") else {
            continue;
        };
        let artifact_kind =
            read_directive_parameter(parameters, "artifact_kind").map(|value| value.to_lowercase());
        let Some(path) = resolve_conversation_preview_path(workspace_path, &raw_path) else {
            continue;
        };
        let Some(definition) = get_conversation_preview_file_type(&path) else {
            continue;
        };
        let citation_kind = match definition.kind {
            "docx" | "xlsx" | "pptx" | "pdf" | "video" | "audio" => Some(definition.kind),
            _ => None,
        };
        let expected_kind = match artifact_kind.as_deref() {
            Some("document") => Some("docx"),
            Some("presentation") => Some("pptx"),
            Some("workbook") => Some("xlsx"),
            _ => None,
        };
        if let Some(citation_kind) = citation_kind {
            if expected_kind.is_none() || expected_kind == Some(citation_kind) {
                references.push(PreviewFileReference {
                    start,
                    end,
                    kind: citation_kind.to_owned(),
                    path,
                    raw: raw_path,
                });
            }
        }
    }

    for caps in regexes.markdown_link.captures_iter(content) {
        let Some(full) = caps.get(0) else { continue };
        let href = caps
            .get(2)
            .map(|m| {
                m.as_str()
                    .trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
            })
            .unwrap_or("");
        let start = full.start();
        let end = full.end();
        if ranges_overlap(start, end, &protected) {
            continue;
        }
        protected.push((start, end));
        push_reference(&mut references, workspace_path, href, start, end);
    }

    for found in regexes.file_url.find_iter(content) {
        let raw = clean_path(found.as_str());
        let start = found.start();
        let end = found.end();
        if ranges_overlap(start, end, &protected) {
            continue;
        }
        protected.push((start, end));
        push_reference(&mut references, workspace_path, &raw, start, end);
    }

    for regex in [
        &regexes.delimited_backtick,
        &regexes.delimited_double,
        &regexes.delimited_single,
    ] {
        for caps in regex.captures_iter(content) {
            let Some(full) = caps.get(0) else { continue };
            let Some(raw_match) = caps.get(1) else {
                continue;
            };
            let raw = raw_match.as_str().trim();
            let start = full.start();
            let end = full.end();
            if raw.is_empty() || ranges_overlap(start, end, &protected) {
                continue;
            }
            protected.push((start, end));
            push_reference(
                &mut references,
                workspace_path,
                raw,
                raw_match.start(),
                raw_match.end(),
            );
        }
    }

    for caps in regexes.file_path.captures_iter(content) {
        let Some(raw_match) = caps.get(1) else {
            continue;
        };
        let raw = raw_match.as_str();
        if raw.is_empty() {
            continue;
        }
        let start = raw_match.start();
        let end = raw_match.end();
        if ranges_overlap(start, end, &protected) {
            continue;
        }
        push_reference(&mut references, workspace_path, raw, start, end);
    }

    let mut sorted = references;
    sorted.sort_by(|left, right| right.start.cmp(&left.start).then(right.end.cmp(&left.end)));
    let mut seen = std::collections::HashSet::new();
    let mut deduplicated: Vec<PreviewFileReference> = Vec::new();
    for reference in sorted {
        let key = normalize_absolute_path(&reference.path);
        if seen.insert(key) {
            deduplicated.push(reference);
        }
    }
    deduplicated.reverse();
    deduplicated
}

pub fn build_conversation_preview_artifact_candidates(
    assistant_text: &str,
    product_turn_id: &str,
    workspace_path: &str,
    file_changes: Option<&[PreviewFileChange]>,
) -> Vec<PreviewArtifactCandidate> {
    let references = extract_conversation_preview_file_references(assistant_text, workspace_path);
    let changes = file_changes.unwrap_or(&[]);
    let mut active_paths = std::collections::HashSet::new();
    let mut reverted_paths = std::collections::HashSet::new();
    for change in changes {
        let resolved = resolve_conversation_preview_path(workspace_path, &change.path)
            .unwrap_or_else(|| change.path.clone());
        let normalized = normalize_absolute_path(&resolved);
        if change.state.as_deref() == Some("reverted") {
            reverted_paths.insert(normalized);
        } else {
            active_paths.insert(normalized);
        }
    }
    let mut sorted = references;
    sorted.sort_by(|left, right| right.start.cmp(&left.start).then(right.end.cmp(&left.end)));
    let mut seen = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    for reference in sorted {
        let Some(definition) = get_conversation_preview_file_type(&reference.path) else {
            continue;
        };
        let normalized_path = normalize_absolute_path(&reference.path);
        if !is_inside_workspace(&normalized_path, workspace_path) {
            continue;
        }
        let requires_file_changes = reference.kind == "markdown" || reference.kind == "html";
        if requires_file_changes
            && (!active_paths.contains(&normalized_path)
                || reverted_paths.contains(&normalized_path))
        {
            continue;
        }
        if !seen.insert(normalized_path) {
            continue;
        }
        candidates.push(PreviewArtifactCandidate {
            artifact_type: definition.artifact_type.to_owned(),
            display_name: path_leaf(&reference.path),
            mime_type: definition.mime_type.to_owned(),
            preview_kind: definition.kind.to_owned(),
            product_turn_id: product_turn_id.to_owned(),
            source_kind: "assistant_preview_card",
            source_ref: reference.path,
            requires_file_changes,
        });
        if candidates.len() >= PREVIEW_CARD_CANDIDATE_LIMIT {
            break;
        }
    }
    candidates
}

/// Parses file change items from a V4 file-changes style payload (used by
/// injected sources and tests).
pub fn parse_file_changes(value: &Json) -> Vec<PreviewFileChange> {
    let Some(items) = value.get("items").and_then(Json::as_array) else {
        return Vec::new();
    };
    let state = value.get("state").and_then(Json::as_str);
    let mapped_state = match state {
        Some("reverted") => Some("reverted".to_owned()),
        Some(_) => Some("active".to_owned()),
        None => None,
    };
    items
        .iter()
        .filter_map(|item| {
            let path = item.get("path").and_then(Json::as_str)?.to_owned();
            Some(PreviewFileChange {
                path,
                state: mapped_state.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_paths_rejects_home_and_traversal() {
        assert_eq!(
            resolve_conversation_preview_path("C:/work/proj", "reports/out.pdf"),
            Some("C:/work/proj/reports/out.pdf".to_owned())
        );
        assert_eq!(
            resolve_conversation_preview_path("/work/proj", "../secret.pdf"),
            None
        );
        assert_eq!(
            resolve_conversation_preview_path("/work/proj", "~/secret.pdf"),
            None
        );
        assert_eq!(
            resolve_conversation_preview_path("/work/proj", "file:///work/proj/a.md"),
            Some("/work/proj/a.md".to_owned())
        );
    }

    #[test]
    fn extracts_markdown_and_quoted_paths() {
        let text = "See [report](docs/report.pdf) and `output/summary.docx`.";
        let refs = extract_conversation_preview_file_references(text, "/work/proj");
        let paths: Vec<&str> = refs
            .iter()
            .map(|reference| reference.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "/work/proj/docs/report.pdf",
                "/work/proj/output/summary.docx"
            ]
        );
    }

    #[test]
    fn markdown_candidates_require_active_file_changes() {
        let text = "Updated [notes](notes.md) and [report](report.pdf).";
        let without_changes =
            build_conversation_preview_artifact_candidates(text, "pt-1", "/work/proj", None);
        assert_eq!(without_changes.len(), 1);
        assert_eq!(without_changes[0].source_ref, "/work/proj/report.pdf");
        let changes = vec![PreviewFileChange {
            path: "notes.md".to_owned(),
            state: Some("active".to_owned()),
        }];
        let with_changes = build_conversation_preview_artifact_candidates(
            text,
            "pt-1",
            "/work/proj",
            Some(&changes),
        );
        assert_eq!(with_changes.len(), 2);
    }
}
