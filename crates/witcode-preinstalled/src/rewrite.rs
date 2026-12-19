use crate::contract::{PreinstalledToolRewriteMode, PreinstalledToolRewriteRule};
use crate::error::PreinstalledError;

fn replace_bytes(input: &[u8], placeholder: &[u8], replacement: &[u8]) -> Vec<u8> {
    let mut parts: Vec<u8> = Vec::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(offset) = find_subslice(&input[cursor..], placeholder) {
        let at = cursor + offset;
        parts.extend_from_slice(&input[cursor..at]);
        parts.extend_from_slice(replacement);
        cursor = at + placeholder.len();
    }
    if cursor == 0 {
        return input.to_vec();
    }
    parts.extend_from_slice(&input[cursor..]);
    parts
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn replace_binary_prefixes(input: &[u8], placeholder: &[u8], replacement: &[u8]) -> Vec<u8> {
    let mut parts: Vec<u8> = Vec::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut search_from = 0usize;
    while let Some(offset) = find_subslice(&input[search_from..], placeholder) {
        let at = search_from + offset;
        let terminator = input[at..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|index| at + index);
        let end = terminator.map_or(input.len(), |index| index + 1);
        let original = &input[at..end];
        let rewritten = replace_bytes(original, placeholder, replacement);
        parts.extend_from_slice(&input[cursor..at]);
        parts.extend_from_slice(&rewritten);
        if original.len() > rewritten.len() {
            parts.resize(parts.len() + (original.len() - rewritten.len()), 0);
        }
        cursor = end;
        search_from = end;
    }
    if cursor == 0 {
        return input.to_vec();
    }
    parts.extend_from_slice(&input[cursor..]);
    parts
}

/// Port of rewritePreinstalledToolBytes from the shared contract (pure byte transform).
pub fn rewrite_preinstalled_tool_bytes(
    input: &[u8],
    rule: &PreinstalledToolRewriteRule,
    installation_dir: &str,
) -> Result<Vec<u8>, PreinstalledError> {
    let placeholder = rule.placeholder.as_bytes();
    let replacement = installation_dir.as_bytes();
    if placeholder.is_empty() {
        return Err(PreinstalledError::extract("empty relocation placeholder"));
    }
    if rule.mode != PreinstalledToolRewriteMode::Text && replacement.len() > placeholder.len() {
        return Err(PreinstalledError::unsupported(
            "installation path exceeds relocation placeholder",
        ));
    }
    match rule.mode {
        PreinstalledToolRewriteMode::Text => Ok(replace_bytes(input, placeholder, replacement)),
        PreinstalledToolRewriteMode::Binary => {
            Ok(replace_binary_prefixes(input, placeholder, replacement))
        }
        PreinstalledToolRewriteMode::BinaryDirPrefix => {
            let mut search_from = 0usize;
            while let Some(offset) = find_subslice(&input[search_from..], placeholder) {
                let at = search_from + offset;
                let next = input.get(at + placeholder.len()).copied();
                if next.is_some_and(|byte| byte != 0 && byte != b'/') {
                    return Err(PreinstalledError::extract(
                        "invalid directory prefix boundary",
                    ));
                }
                search_from = at + placeholder.len();
            }
            let mut padded = vec![b'/'; placeholder.len()];
            padded[..replacement.len()].copy_from_slice(replacement);
            Ok(replace_bytes(input, placeholder, &padded))
        }
    }
}
