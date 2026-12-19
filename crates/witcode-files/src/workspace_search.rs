//! Workspace file search scoring and filtering (mirrors upstream `workspaceFileSearch.ts`).

use std::cmp::Ordering;

use crate::util::{locale_compare, utf16_len};

pub const WORKSPACE_FILE_SEARCH_DISPLAY_CAP: usize = 1000;

#[derive(Debug, Clone)]
pub struct WorkspaceFileSearchCandidate {
    pub id: String,
    pub name: String,
    pub path: String,
    pub relative_path: String,
    pub is_directory: bool,
    lowercase_name: String,
    lowercase_relative_path: String,
    lowercase_path: String,
}

impl WorkspaceFileSearchCandidate {
    pub fn new(name: String, path: String, relative_path: String, is_directory: bool) -> Self {
        let lowercase_name = name.trim().to_lowercase();
        let lowercase_relative_path = relative_path.trim().to_lowercase();
        let lowercase_path = path.trim().to_lowercase();
        Self {
            id: relative_path.clone(),
            name,
            path,
            relative_path,
            is_directory,
            lowercase_name,
            lowercase_relative_path,
            lowercase_path,
        }
    }
}

/// Returns the UTF-16 index of `needle` in `haystack`, searching from `start`
/// (UTF-16 code unit offset), mirroring `String.prototype.indexOf`.
fn utf16_index_of(haystack: &str, needle: &str, start: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(start.min(utf16_len(haystack)));
    }
    let haystack_units: Vec<u16> = haystack.encode_utf16().collect();
    let needle_units: Vec<u16> = needle.encode_utf16().collect();
    if needle_units.len() > haystack_units.len() || start > haystack_units.len() {
        return None;
    }
    for index in start..=haystack_units.len() - needle_units.len() {
        if haystack_units[index..index + needle_units.len()] == needle_units[..] {
            return Some(index);
        }
    }
    None
}

/// Mirror of `scoreWorkspaceFileFuzzyMatch`, with inputs pre-normalized.
fn score_normalized_fuzzy_match(normalized_text: &str, normalized_query: &str) -> Option<i64> {
    if normalized_text.is_empty() {
        return None;
    }
    if normalized_query.is_empty() {
        return Some(0);
    }
    let text_len = utf16_len(normalized_text) as i64;
    let query_len = utf16_len(normalized_query) as i64;
    if normalized_text.starts_with(normalized_query) {
        return Some(text_len - query_len);
    }
    if let Some(index) = utf16_index_of(normalized_text, normalized_query, 0) {
        return Some(100 + index as i64);
    }
    let mut score: i64 = 200;
    let mut search_start: usize = 0;
    for ch in normalized_query.chars() {
        let mut buffer = [0u16; 2];
        let encoded = ch.encode_utf16(&mut buffer);
        let needle = String::from_utf16_lossy(encoded);
        let found = utf16_index_of(normalized_text, &needle, search_start)?;
        score += (found - search_start) as i64;
        search_start = found + encoded.len();
    }
    Some(score + (text_len - query_len))
}

/// Mirror of `getWorkspaceFileSearchCandidateScore`.
pub fn candidate_score(candidate: &WorkspaceFileSearchCandidate, query: &str) -> Option<i64> {
    let normalized_query = query.trim().to_lowercase();
    if normalized_query.is_empty() {
        return Some(0);
    }
    let name_score = score_normalized_fuzzy_match(&candidate.lowercase_name, &normalized_query);
    let relative_score =
        score_normalized_fuzzy_match(&candidate.lowercase_relative_path, &normalized_query);
    let path_score = score_normalized_fuzzy_match(&candidate.lowercase_path, &normalized_query);
    let keyword_score = match (relative_score, path_score) {
        (None, None) => None,
        (left, right) => {
            let left = left.map(|score| score + 300);
            let right = right.map(|score| score + 300);
            match (left, right) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        }
    };
    let relative_with_penalty = relative_score.map(|score| score + 25);
    let mut best: Option<i64> = None;
    for value in [name_score, relative_with_penalty, keyword_score]
        .into_iter()
        .flatten()
    {
        best = Some(match best {
            Some(current) => current.min(value),
            None => value,
        });
    }
    best
}

fn compare_scored(
    left_score: i64,
    left_index: usize,
    left_name: &str,
    right_score: i64,
    right_index: usize,
    right_name: &str,
) -> Ordering {
    left_score
        .cmp(&right_score)
        .then_with(|| left_index.cmp(&right_index))
        .then_with(|| locale_compare(left_name, right_name))
}

/// Filters, sorts and limits candidates exactly like
/// `filterWorkspaceFileSearchCandidates` (default `requireQuery = false`).
pub fn filter_workspace_file_search_candidates(
    candidates: &[WorkspaceFileSearchCandidate],
    query: &str,
    limit: usize,
) -> Vec<WorkspaceFileSearchCandidate> {
    let normalized_query = query.trim().to_lowercase();
    if normalized_query.is_empty() {
        // Default priority: files before directories, stable in index order.
        let mut indexed: Vec<(usize, &WorkspaceFileSearchCandidate)> =
            candidates.iter().enumerate().collect();
        indexed.sort_by(|(left_index, left), (right_index, right)| {
            let left_priority = usize::from(left.is_directory);
            let right_priority = usize::from(right.is_directory);
            left_priority
                .cmp(&right_priority)
                .then_with(|| left_index.cmp(right_index))
        });
        return indexed
            .into_iter()
            .take(limit)
            .map(|(_, candidate)| candidate.clone())
            .collect();
    }

    let mut scored: Vec<(i64, usize, &WorkspaceFileSearchCandidate)> = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if let Some(score) = candidate_score(candidate, &normalized_query) {
            scored.push((score, index, candidate));
        }
    }
    scored.sort_by(
        |(left_score, left_index, left), (right_score, right_index, right)| {
            compare_scored(
                *left_score,
                *left_index,
                &left.name,
                *right_score,
                *right_index,
                &right.name,
            )
        },
    );
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, candidate)| candidate.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(name: &str, rel: &str, dir: bool) -> WorkspaceFileSearchCandidate {
        WorkspaceFileSearchCandidate::new(
            name.to_owned(),
            format!("/root/{rel}"),
            rel.to_owned(),
            dir,
        )
    }

    #[test]
    fn scoring_matches_upstream_examples() {
        assert_eq!(score_normalized_fuzzy_match("main.rs", "main"), Some(3));
        assert_eq!(
            score_normalized_fuzzy_match("src/main.rs", "main"),
            Some(104)
        );
        assert_eq!(
            score_normalized_fuzzy_match("src/main.rs", "smr"),
            Some(215)
        );
        assert_eq!(score_normalized_fuzzy_match("abc", "xyz"), None);
        assert_eq!(score_normalized_fuzzy_match("", "a"), None);
    }

    #[test]
    fn empty_query_orders_files_before_directories() {
        let candidates = vec![
            candidate("src", "src", true),
            candidate("b.txt", "b.txt", false),
            candidate("a.txt", "a.txt", false),
        ];
        let result = filter_workspace_file_search_candidates(&candidates, "  ", 10);
        let names: Vec<&str> = result.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["b.txt", "a.txt", "src"]);
    }

    #[test]
    fn query_prefers_name_matches_and_respects_limit() {
        let candidates = vec![
            candidate("other.rs", "deep/other.rs", false),
            candidate("main.rs", "src/main.rs", false),
            candidate("main", "src/main", true),
        ];
        let result = filter_workspace_file_search_candidates(&candidates, "main", 2);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].name, "main");
        assert_eq!(result[1].name, "main.rs");
    }
}
