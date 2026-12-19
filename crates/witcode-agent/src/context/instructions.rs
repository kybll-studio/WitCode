//! Instruction file blocks, change announcements and memory index formatting
//! ported from `context/sections/instruction-files.ts`,
//! `context/sections/request-user-context.ts` and `memory/index-content.ts`.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::context::{
    ContextMetaUserAttachmentSource, InstructionAnnouncement, InstructionAnnouncementFile,
    InstructionFile, InstructionRefreshReason, ResolvedUserInstructionSource,
    ResolvedUserInstructions, UserInstructionSourceScope,
};

pub const INSTRUCTIONS_PREAMBLE: &str = "Codebase and user instructions are shown below. Be sure to adhere to these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST follow them exactly as written.";

pub const INSTRUCTION_TYPE_PROJECT: &str = "project instructions, checked into the codebase";
pub const INSTRUCTION_TYPE_USER: &str = "user's private global instructions for all projects";
pub const INSTRUCTION_TYPE_AUTO_MEMORY: &str = "user's auto-memory, persists across conversations";

const INSTRUCTION_TYPES: [&str; 3] = [
    INSTRUCTION_TYPE_PROJECT,
    INSTRUCTION_TYPE_USER,
    INSTRUCTION_TYPE_AUTO_MEMORY,
];

const MEMORY_INDEX_FILE_NAME: &str = "MEMORY.md";
const MEMORY_INDEX_LINE_LIMIT: usize = 200;
const MEMORY_INDEX_CHARACTER_LIMIT: usize = 25_000;
const OMITTED_LINE_PREVIEW_MAX_CHARS: usize = 80;

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Upstream `renderInstructionFile`.
pub fn render_instruction_file(file: &InstructionFile) -> String {
    format!(
        "Contents of {} ({}):\n\n{}",
        file.path, file.instruction_type, file.body
    )
}

/// Upstream `renderInstructionAnnouncement`.
pub fn render_instruction_announcement(files: &[InstructionFile]) -> String {
    let body = files
        .iter()
        .map(render_instruction_file)
        .collect::<Vec<_>>()
        .join("\n\n");
    format!("{INSTRUCTIONS_PREAMBLE}\n\n{body}")
}

/// Upstream `renderInstructionDelta`.
pub fn render_instruction_delta(
    changed: &[InstructionFile],
    removed: &[String],
    reason: InstructionRefreshReason,
) -> String {
    let reason_text = match reason {
        InstructionRefreshReason::SessionStart => "when this session started",
        InstructionRefreshReason::Compaction => "after the conversation was compacted",
    };
    let reread = format!("Instruction files were re-read {reason_text}");
    let head = if changed.is_empty() {
        format!("{reread}.")
    } else {
        let blocks = changed
            .iter()
            .map(render_instruction_file)
            .collect::<Vec<_>>()
            .join("\n\n");
        format!(
            "{reread}; these differ from their earlier copies — each replaces its earlier copy, and the instructions preamble above still applies:\n\n{blocks}"
        )
    };
    let mut parts = vec![head];
    for path in removed {
        parts.push(format!("Instructions no longer present: {path}"));
    }
    parts.join("\n\n")
}

/// Upstream `createInstructionFile`: trims body and computes sha256 once.
pub fn create_instruction_file(
    path: impl Into<String>,
    instruction_type: impl Into<String>,
    body: &str,
) -> InstructionFile {
    let trimmed = body.trim().to_string();
    let hash = sha256_hex(&trimmed);
    InstructionFile {
        path: path.into(),
        instruction_type: instruction_type.into(),
        body: trimmed,
        hash,
    }
}

/// Upstream `instructionFileRecord`.
pub fn instruction_file_record(file: &InstructionFile) -> InstructionAnnouncementFile {
    InstructionAnnouncementFile {
        path: file.path.clone(),
        instruction_type: file.instruction_type.clone(),
        hash: file.hash.clone(),
    }
}

/// Upstream `parseInstructionAnnouncement`.
pub fn parse_instruction_announcement(value: &Value) -> Option<InstructionAnnouncement> {
    let object = value.as_object()?;
    let files_value = object.get("files")?.as_array()?;
    let mut files = Vec::with_capacity(files_value.len());
    for file in files_value {
        let record = file.as_object()?;
        let path = record.get("path")?.as_str()?.to_string();
        let instruction_type = record.get("type")?.as_str()?.to_string();
        let hash = record.get("hash")?.as_str()?.to_string();
        files.push(InstructionAnnouncementFile {
            path,
            instruction_type,
            hash,
        });
    }
    let removed = match object.get("removed") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut paths = Vec::with_capacity(items.len());
            for item in items {
                paths.push(item.as_str()?.to_string());
            }
            Some(paths)
        }
        _ => return None,
    };
    let reason = match object.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => match text.as_str() {
            "session_start" => Some(InstructionRefreshReason::SessionStart),
            "compaction" => Some(InstructionRefreshReason::Compaction),
            _ => return None,
        },
        _ => return None,
    };
    Some(InstructionAnnouncement {
        files,
        removed: removed.filter(|values| !values.is_empty()),
        reason,
    })
}

/// Upstream `normalizedInstructionSources`.
pub fn normalized_instruction_sources(
    instructions: &ResolvedUserInstructions,
) -> Vec<ResolvedUserInstructionSource> {
    if let Some(sources) = &instructions.sources {
        if !sources.is_empty() {
            return sources.clone();
        }
    }
    vec![ResolvedUserInstructionSource {
        scope: UserInstructionSourceScope::Workspace,
        file_path: instructions.file_path.clone(),
        file_name: instructions.file_name.clone(),
        content: instructions.content.clone(),
        bytes_read: instructions.bytes_read,
        size_bytes: instructions.size_bytes,
        truncated: instructions.truncated,
    }]
}

/// Upstream `parseLegacyInstructionFiles`: split an old full announcement by
/// its `Contents of <path> (<type>):` headings.
pub fn parse_legacy_instruction_files(content: &str) -> Vec<InstructionAnnouncementFile> {
    let mut headings: Vec<(usize, usize, String, String)> = Vec::new();
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        let trimmed_line = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = trimmed_line.strip_prefix("Contents of ") {
            if let Some((path_part, type_part)) = rest.rsplit_once(" (") {
                if let Some(type_part) = type_part.strip_suffix("):") {
                    if INSTRUCTION_TYPES.contains(&type_part) {
                        let heading_end = offset + trimmed_line.len();
                        headings.push((
                            offset,
                            heading_end,
                            path_part.to_string(),
                            type_part.to_string(),
                        ));
                    }
                }
            }
        }
        offset += line.len();
    }
    let mut records = Vec::with_capacity(headings.len());
    for (index, (_start, heading_end, path, instruction_type)) in headings.iter().enumerate() {
        let end = headings
            .get(index + 1)
            .map(|(next_start, _, _, _)| *next_start)
            .unwrap_or(content.len());
        let body = content[*heading_end..end].trim_start_matches(['\r', '\n']);
        records.push(instruction_file_record(&create_instruction_file(
            path.clone(),
            instruction_type.clone(),
            body,
        )));
    }
    records
}

/// Upstream `join(memoryRoot, "MEMORY.md")` (platform separator simplified to
/// `/`, the storage-facing path string is compared textually).
pub fn memory_index_file_path(memory_root: &str) -> String {
    let root = memory_root.trim_end_matches(['/', '\\']);
    format!("{root}/{MEMORY_INDEX_FILE_NAME}")
}

/// Upstream `formatProjectMemoryIndexContent`: strip leading frontmatter and
/// top-level HTML comments, then enforce line/character limits.
pub fn format_project_memory_index_content(content: &str) -> String {
    let without_frontmatter = strip_leading_frontmatter(content);
    let cleaned = strip_top_level_html_comments(&without_frontmatter);
    format_memory_index_content(&cleaned)
}

fn strip_leading_frontmatter(content: &str) -> String {
    let trimmed = content.strip_prefix('\u{feff}').unwrap_or(content);
    if !trimmed.starts_with("---") {
        return content.to_string();
    }
    let rest = &trimmed[3..];
    if !rest.starts_with([' ', '\t', '\r', '\n']) {
        return content.to_string();
    }
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'));
    let Some(rest) = rest else {
        return content.to_string();
    };
    let Some(end) = rest.find("---") else {
        return content.to_string();
    };
    let mut after = &rest[end + 3..];
    if let Some(stripped) = after.strip_prefix("\r\n") {
        after = stripped;
    } else if let Some(stripped) = after.strip_prefix('\n') {
        after = stripped;
    } else if let Some(stripped) = after.strip_prefix([' ', '\t']) {
        after = stripped.trim_start_matches([' ', '\t']);
        after = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after);
    }
    after.to_string()
}

fn strip_top_level_html_comments(content: &str) -> String {
    if !content.contains("<!--") {
        return content.to_string();
    }
    // Remove HTML comments outside fenced code blocks. Inline comments inside
    // prose are retained when the line has other visible content.
    let mut result = String::with_capacity(content.len());
    let mut in_fence = false;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            result.push_str(line);
            continue;
        }
        if !in_fence {
            let without = remove_html_comments(line);
            if trimmed.starts_with("<!--") && without.trim().is_empty() {
                continue;
            }
            result.push_str(&without);
        } else {
            result.push_str(line);
        }
    }
    result
}

fn remove_html_comments(line: &str) -> String {
    let mut output = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find("<!--") {
        let Some(rel_end) = rest[start + 4..].find("-->") else {
            break;
        };
        output.push_str(&rest[..start]);
        rest = &rest[start + 4 + rel_end + 3..];
    }
    output.push_str(rest);
    output
}

fn format_bytes(value: usize) -> String {
    let kilobytes = value as f64 / 1024.0;
    if kilobytes < 1.0 {
        return format!("{value} bytes");
    }
    let trim = |text: String| text.strip_suffix(".0").map(str::to_string).unwrap_or(text);
    if kilobytes < 1024.0 {
        return format!("{}KB", trim(format!("{kilobytes:.1}")));
    }
    let megabytes = kilobytes / 1024.0;
    if megabytes < 1024.0 {
        return format!("{}MB", trim(format!("{megabytes:.1}")));
    }
    let gigabytes = megabytes / 1024.0;
    format!("{}GB", trim(format!("{gigabytes:.1}")))
}

/// Upstream `formatMemoryIndexContent`.
pub fn format_memory_index_content(content: &str) -> String {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let char_count = trimmed.chars().count();
    let line_count = trimmed.lines().count();
    let line_truncated = line_count > MEMORY_INDEX_LINE_LIMIT;
    let character_truncated = char_count > MEMORY_INDEX_CHARACTER_LIMIT;
    if !line_truncated && !character_truncated {
        return trimmed.to_string();
    }

    let mut truncated = if line_truncated {
        trimmed
            .lines()
            .take(MEMORY_INDEX_LINE_LIMIT)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        trimmed.to_string()
    };
    let truncated_len = truncated.chars().count();
    if truncated_len > MEMORY_INDEX_CHARACTER_LIMIT {
        let chars: Vec<char> = truncated.chars().collect();
        let slice = &chars[..MEMORY_INDEX_CHARACTER_LIMIT];
        let final_newline = slice.iter().rposition(|ch| *ch == '\n');
        let cut = final_newline
            .filter(|position| *position > 0)
            .unwrap_or(MEMORY_INDEX_CHARACTER_LIMIT);
        truncated = slice[..cut].iter().collect();
    }

    let size_description = if character_truncated && !line_truncated {
        format!(
            "{} (limit: {}) — index entries are too long",
            format_bytes(char_count),
            format_bytes(MEMORY_INDEX_CHARACTER_LIMIT)
        )
    } else if line_truncated && !character_truncated {
        format!("{line_count} lines (limit: {MEMORY_INDEX_LINE_LIMIT})")
    } else {
        format!("{line_count} lines and {}", format_bytes(char_count))
    };

    let truncated_chars = truncated.chars().count();
    let original_chars: Vec<char> = trimmed.chars().collect();
    let next_is_newline = original_chars.get(truncated_chars) == Some(&'\n');
    let retained_lines = if next_is_newline {
        truncated.split('\n').count()
    } else {
        0
    };
    let omitted_slice: String = original_chars
        .iter()
        .skip(truncated_chars + usize::from(next_is_newline))
        .collect();
    let omitted_line = omitted_slice
        .split('\n')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let preview = preview_omitted_line(&omitted_line);
    let omitted_description = if retained_lines == 0 {
        format!("everything after the first {truncated_chars} characters of line 1 was cut off")
    } else {
        format!(
            "{} of {line_count} lines were cut off, starting at line {}{}",
            line_count - retained_lines,
            retained_lines + 1,
            if preview.is_empty() {
                String::new()
            } else {
                format!(" (\"{preview}\")")
            }
        )
    };
    format!(
        "{truncated}\n\n> WARNING: MEMORY.md is {size_description}. Only part of it was loaded: {omitted_description}. Keep index entries to one line under ~200 chars; move detail into topic files."
    )
}

fn preview_omitted_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= OMITTED_LINE_PREVIEW_MAX_CHARS {
        return line.to_string();
    }
    let prefix: String = chars[..OMITTED_LINE_PREVIEW_MAX_CHARS - 1].iter().collect();
    let prefix_trimmed = prefix.trim_end();
    format!("{prefix_trimmed}…")
}

/// Build the request-user-context instruction files: user/project instruction
/// files first, then the project memory index. Empty bodies are omitted.
pub fn build_instruction_files(
    user_instructions: Option<&ResolvedUserInstructions>,
    memory_root: Option<&str>,
    memory_index_content: Option<&str>,
) -> Vec<InstructionFile> {
    let mut files = Vec::new();
    if let Some(instructions) = user_instructions {
        for source in normalized_instruction_sources(instructions) {
            let body = if source.truncated {
                format!(
                    "{}\n\n[File truncated: {}]",
                    source.content, source.file_name
                )
            } else {
                source.content.clone()
            };
            let trimmed = body.trim();
            if trimmed.is_empty() {
                continue;
            }
            let instruction_type = if source.scope == UserInstructionSourceScope::User {
                INSTRUCTION_TYPE_USER
            } else {
                INSTRUCTION_TYPE_PROJECT
            };
            files.push(create_instruction_file(
                source.file_path,
                instruction_type,
                trimmed,
            ));
        }
    }
    if let (Some(memory_root), Some(index_content)) = (memory_root, memory_index_content) {
        let formatted = format_project_memory_index_content(index_content);
        if !formatted.is_empty() {
            files.push(create_instruction_file(
                memory_index_file_path(memory_root),
                INSTRUCTION_TYPE_AUTO_MEMORY,
                &formatted,
            ));
        }
    }
    files
}

/// Upstream `ContextMetaUserAttachmentSource` mapping helper kept explicit so
/// callers know which sources flow into `metaUserAttachments`.
pub fn meta_user_attachment_source(
    source: crate::context::ContextSource,
) -> Option<ContextMetaUserAttachmentSource> {
    match source {
        crate::context::ContextSource::RequestUserContext => {
            Some(ContextMetaUserAttachmentSource::ContextPrefix)
        }
        crate::context::ContextSource::SessionContext => {
            Some(ContextMetaUserAttachmentSource::SessionContext)
        }
        _ => None,
    }
}
