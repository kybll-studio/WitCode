//! Edit string matching strategies.
//! Ported from `core/src/tool/edit-matchers.ts` (WitCode v4.2.0).
//!
//! Layers: exact -> quote normalized -> line-number prefix stripped ->
//! escape normalized -> unicode escape normalized -> line trimmed ->
//! indentation flexible -> block anchor (Levenshtein >= 0.8).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditMatchStrategy {
    Exact,
    QuoteNormalized,
    LineNumberPrefixStripped,
    EscapeNormalized,
    UnicodeEscapeNormalized,
    LineTrimmed,
    IndentationFlexible,
    BlockAnchor,
}

impl EditMatchStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::QuoteNormalized => "quote_normalized",
            Self::LineNumberPrefixStripped => "line_number_prefix_stripped",
            Self::EscapeNormalized => "escape_normalized",
            Self::UnicodeEscapeNormalized => "unicode_escape_normalized",
            Self::LineTrimmed => "line_trimmed",
            Self::IndentationFlexible => "indentation_flexible",
            Self::BlockAnchor => "block_anchor",
        }
    }

    fn is_broad(self) -> bool {
        matches!(
            self,
            Self::LineTrimmed | Self::IndentationFlexible | Self::BlockAnchor
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditMatchResult {
    Matched {
        actual_string: String,
        strategy: EditMatchStrategy,
        candidate_count: usize,
    },
    Ambiguous {
        strategy: EditMatchStrategy,
        candidate_count: usize,
    },
    NotFound,
}

const BLOCK_ANCHOR_MIN_SIMILARITY: f64 = 0.8;
const LEFT_SINGLE_CURLY_QUOTE: char = '\u{2018}';
const RIGHT_SINGLE_CURLY_QUOTE: char = '\u{2019}';
const LEFT_DOUBLE_CURLY_QUOTE: char = '\u{201C}';
const RIGHT_DOUBLE_CURLY_QUOTE: char = '\u{201D}';

#[derive(Debug, Clone)]
struct Candidate {
    value: String,
}

pub fn find_edit_match(content: &str, search: &str, replace_all: bool) -> EditMatchResult {
    let exact = collect_substring_candidates(content, search);
    if !exact.is_empty() {
        return to_match_result(EditMatchStrategy::Exact, exact);
    }

    let strategies = [
        EditMatchStrategy::QuoteNormalized,
        EditMatchStrategy::LineNumberPrefixStripped,
        EditMatchStrategy::EscapeNormalized,
        EditMatchStrategy::UnicodeEscapeNormalized,
        EditMatchStrategy::LineTrimmed,
        EditMatchStrategy::IndentationFlexible,
        EditMatchStrategy::BlockAnchor,
    ];

    for strategy in strategies {
        if replace_all && strategy.is_broad() {
            continue;
        }
        let candidates = collect_candidates(strategy, content, search);
        if candidates.is_empty() {
            continue;
        }
        return to_match_result(strategy, candidates);
    }
    EditMatchResult::NotFound
}

pub fn normalize_line_endings(content: &str) -> String {
    content.replace("\r\n", "\n")
}

pub fn normalize_replacement_for_match(strategy: EditMatchStrategy, new_string: &str) -> String {
    if strategy == EditMatchStrategy::EscapeNormalized {
        unescape_visible_characters(new_string)
    } else {
        new_string.to_string()
    }
}

pub fn preserve_quote_style(old_string: &str, actual_old_string: &str, new_string: &str) -> String {
    if old_string == actual_old_string {
        return new_string.to_string();
    }
    let mut result = new_string.to_string();
    if actual_old_string.contains(LEFT_DOUBLE_CURLY_QUOTE)
        || actual_old_string.contains(RIGHT_DOUBLE_CURLY_QUOTE)
    {
        result = apply_curly_double_quotes(&result);
    }
    if actual_old_string.contains(LEFT_SINGLE_CURLY_QUOTE)
        || actual_old_string.contains(RIGHT_SINGLE_CURLY_QUOTE)
    {
        result = apply_curly_single_quotes(&result);
    }
    result
}

fn collect_candidates(strategy: EditMatchStrategy, content: &str, search: &str) -> Vec<Candidate> {
    match strategy {
        EditMatchStrategy::Exact => collect_substring_candidates(content, search),
        EditMatchStrategy::QuoteNormalized => {
            collect_normalized_candidates(content, search, normalize_quotes)
        }
        EditMatchStrategy::LineNumberPrefixStripped => {
            match strip_read_line_number_prefixes(search) {
                Some(stripped) if stripped != search => {
                    collect_substring_candidates(content, &stripped)
                }
                _ => Vec::new(),
            }
        }
        EditMatchStrategy::EscapeNormalized => {
            let unescaped = unescape_visible_characters(search);
            if unescaped == search {
                Vec::new()
            } else {
                collect_substring_candidates(content, &unescaped)
            }
        }
        EditMatchStrategy::UnicodeEscapeNormalized => {
            let unescaped = unescape_unicode_characters(search);
            if unescaped == search {
                Vec::new()
            } else {
                collect_substring_candidates(content, &unescaped)
            }
        }
        EditMatchStrategy::LineTrimmed => collect_line_trimmed_candidates(content, search),
        EditMatchStrategy::IndentationFlexible => {
            collect_indentation_flexible_candidates(content, search)
        }
        EditMatchStrategy::BlockAnchor => collect_block_anchor_candidates(content, search),
    }
}

fn to_match_result(strategy: EditMatchStrategy, candidates: Vec<Candidate>) -> EditMatchResult {
    let candidate_count = candidates.len();
    let mut unique_values: Vec<String> = Vec::new();
    for candidate in &candidates {
        if !unique_values.contains(&candidate.value) {
            unique_values.push(candidate.value.clone());
        }
    }
    if unique_values.len() != 1 {
        return EditMatchResult::Ambiguous {
            strategy,
            candidate_count,
        };
    }
    EditMatchResult::Matched {
        actual_string: unique_values.remove(0),
        strategy,
        candidate_count,
    }
}

fn collect_substring_candidates(content: &str, search: &str) -> Vec<Candidate> {
    if search.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let mut position = 0usize;
    while position <= content.len() {
        let Some(relative) = content[position..].find(search) else {
            break;
        };
        let index = position + relative;
        candidates.push(Candidate {
            value: search.to_string(),
        });
        position = index + search.len().max(1);
    }
    candidates
}

fn normalize_quotes(value: &str) -> String {
    value
        .replace([LEFT_SINGLE_CURLY_QUOTE, RIGHT_SINGLE_CURLY_QUOTE], "'")
        .replace([LEFT_DOUBLE_CURLY_QUOTE, RIGHT_DOUBLE_CURLY_QUOTE], "\"")
}

fn collect_normalized_candidates(
    content: &str,
    search: &str,
    normalize: fn(&str) -> String,
) -> Vec<Candidate> {
    let normalized_content = normalize(content);
    let normalized_search = normalize(search);
    if normalized_search.is_empty() {
        return Vec::new();
    }
    let content_chars: Vec<char> = content.chars().collect();
    let search_char_len = search.chars().count();
    let normalized_chars: Vec<char> = normalized_content.chars().collect();
    let needles: Vec<char> = normalized_search.chars().collect();
    let mut candidates = Vec::new();
    let mut position = 0usize;
    while position + needles.len() <= normalized_chars.len() {
        if normalized_chars[position..position + needles.len()] == needles[..] {
            let end = (position + search_char_len).min(content_chars.len());
            let value: String = content_chars[position.min(content_chars.len())..end]
                .iter()
                .collect();
            candidates.push(Candidate { value });
            position += needles.len().max(1);
        } else {
            position += 1;
        }
    }
    candidates
}

/// Strip Read-style line prefixes (`12: text` or `12\ttext`) from every line.
/// Returns None unless every line has a prefix.
pub fn strip_read_line_number_prefixes(search: &str) -> Option<String> {
    let lines: Vec<&str> = search.split('\n').collect();
    let mut stripped = Vec::with_capacity(lines.len());
    for line in lines {
        let bytes = line.as_bytes();
        let mut index = 0;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == 0 || index >= bytes.len() {
            return None;
        }
        let rest = &line[index..];
        let after_prefix = rest
            .strip_prefix(": ")
            .or_else(|| rest.strip_prefix('\t'))?;
        stripped.push(after_prefix.to_string());
    }
    Some(stripped.join("\n"))
}

fn unescape_visible_characters(search: &str) -> String {
    let chars: Vec<char> = search.chars().collect();
    let mut out = String::with_capacity(search.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\\' && index + 1 < chars.len() {
            let token = chars[index + 1];
            match token {
                'n' => {
                    out.push('\n');
                    index += 2;
                    continue;
                }
                't' => {
                    out.push('\t');
                    index += 2;
                    continue;
                }
                'r' => {
                    out.push('\r');
                    index += 2;
                    continue;
                }
                '"' | '\'' | '`' | '\\' | '$' => {
                    out.push(token);
                    index += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn unescape_unicode_characters(search: &str) -> String {
    let chars: Vec<char> = search.chars().collect();
    let mut out = String::with_capacity(search.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\\' && index + 1 < chars.len() {
            if chars[index + 1] == '\\' {
                out.push('\\');
                out.push('\\');
                index += 2;
                continue;
            }
            if chars[index + 1] == 'u' && index + 5 < chars.len() {
                let hex: String = chars[index + 2..index + 6].iter().collect();
                if hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    if let Ok(code) = u32::from_str_radix(&hex, 16) {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                            index += 6;
                            continue;
                        }
                    }
                }
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn trim_trailing_empty_line(lines: &[String]) -> Vec<String> {
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines[..lines.len() - 1].to_vec()
    } else {
        lines.to_vec()
    }
}

fn collect_line_trimmed_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_owned: Vec<String> = search.split('\n').map(str::to_string).collect();
    let search_lines = trim_trailing_empty_line(&search_owned);
    if search_lines.is_empty() || search_lines.len() > content_lines.len() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for index in 0..=content_lines.len() - search_lines.len() {
        let block = &content_lines[index..index + search_lines.len()];
        if block
            .iter()
            .zip(search_lines.iter())
            .all(|(line, search_line)| line.trim() == search_line.trim())
        {
            candidates.push(Candidate {
                value: block.join("\n"),
            });
        }
    }
    candidates
}

fn remove_common_indent(lines: &[&str]) -> String {
    let non_empty: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return lines.join("\n");
    }
    let min_indent = non_empty
        .iter()
        .map(|line| line.chars().take_while(|c| *c == ' ' || *c == '\t').count())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                (*line).to_string()
            } else {
                line.chars().skip(min_indent).collect::<String>()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn collect_indentation_flexible_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_owned: Vec<String> = search.split('\n').map(str::to_string).collect();
    let search_lines_owned = trim_trailing_empty_line(&search_owned);
    if search_lines_owned.len() < 2 || search_lines_owned.len() > content_lines.len() {
        return Vec::new();
    }
    let search_lines: Vec<&str> = search_lines_owned.iter().map(String::as_str).collect();
    let normalized_search = remove_common_indent(&search_lines);
    let mut candidates = Vec::new();
    for index in 0..=content_lines.len() - search_lines.len() {
        let block = &content_lines[index..index + search_lines.len()];
        if remove_common_indent(block) != normalized_search {
            continue;
        }
        candidates.push(Candidate {
            value: block.join("\n"),
        });
    }
    candidates
}

fn collect_block_anchor_candidates(content: &str, search: &str) -> Vec<Candidate> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let search_owned: Vec<String> = search.split('\n').map(str::to_string).collect();
    let search_lines_owned = trim_trailing_empty_line(&search_owned);
    if search_lines_owned.len() < 3 || search_lines_owned.len() > content_lines.len() {
        return Vec::new();
    }
    let search_lines: Vec<&str> = search_lines_owned.iter().map(String::as_str).collect();
    let first = search_lines[0].trim();
    let last = search_lines[search_lines.len() - 1].trim();
    let mut candidates = Vec::new();
    for index in 0..=content_lines.len() - search_lines.len() {
        let block = &content_lines[index..index + search_lines.len()];
        if block[0].trim() != first {
            continue;
        }
        if block[block.len() - 1].trim() != last {
            continue;
        }
        if average_middle_similarity(block, &search_lines) < BLOCK_ANCHOR_MIN_SIMILARITY {
            continue;
        }
        candidates.push(Candidate {
            value: block.join("\n"),
        });
    }
    candidates
}

fn average_middle_similarity(actual: &[&str], expected: &[&str]) -> f64 {
    if actual.len() <= 2 {
        return 1.0;
    }
    let mut total = 0.0;
    let mut count = 0.0;
    for index in 1..actual.len() - 1 {
        total += line_similarity(actual[index].trim(), expected[index].trim());
        count += 1.0;
    }
    if count == 0.0 {
        1.0
    } else {
        total / count
    }
}

fn line_similarity(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    let max_length = left_chars.len().max(right_chars.len());
    if max_length == 0 {
        return 1.0;
    }
    1.0 - (levenshtein_distance(&left_chars, &right_chars) as f64) / (max_length as f64)
}

pub fn levenshtein_distance(left: &[char], right: &[char]) -> usize {
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (left_index, left_char) in left.iter().enumerate() {
        current[0] = left_index + 1;
        for (right_index, right_char) in right.iter().enumerate() {
            let cost = if left_char == right_char { 0 } else { 1 };
            current[right_index + 1] = (current[right_index] + 1)
                .min(previous[right_index + 1] + 1)
                .min(previous[right_index] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn apply_curly_double_quotes(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(index, ch)| {
            if *ch != '"' {
                *ch
            } else if is_opening_quote_context(&chars, index) {
                LEFT_DOUBLE_CURLY_QUOTE
            } else {
                RIGHT_DOUBLE_CURLY_QUOTE
            }
        })
        .collect()
}

fn apply_curly_single_quotes(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(index, ch)| {
            if *ch != '\'' {
                return *ch;
            }
            let previous = if index > 0 {
                Some(chars[index - 1])
            } else {
                None
            };
            let next = chars.get(index + 1).copied();
            if previous.is_some_and(|c| c.is_alphabetic())
                && next.is_some_and(|c| c.is_alphabetic())
            {
                RIGHT_SINGLE_CURLY_QUOTE
            } else if is_opening_quote_context(&chars, index) {
                LEFT_SINGLE_CURLY_QUOTE
            } else {
                RIGHT_SINGLE_CURLY_QUOTE
            }
        })
        .collect()
}

fn is_opening_quote_context(chars: &[char], index: usize) -> bool {
    if index == 0 {
        return true;
    }
    matches!(
        chars[index - 1],
        ' ' | '\t' | '\n' | '\r' | '(' | '[' | '{' | '\u{2014}' | '\u{2013}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_match_and_ambiguity() {
        let matched = find_edit_match("a\nfoo\nb", "foo", false);
        assert_eq!(
            matched,
            EditMatchResult::Matched {
                actual_string: "foo".into(),
                strategy: EditMatchStrategy::Exact,
                candidate_count: 1
            }
        );
        let repeated = find_edit_match("x x x", "x", false);
        assert_eq!(
            repeated,
            EditMatchResult::Matched {
                actual_string: "x".into(),
                strategy: EditMatchStrategy::Exact,
                candidate_count: 3
            }
        );
        assert_eq!(
            find_edit_match("abc", "zzz", false),
            EditMatchResult::NotFound
        );
    }

    #[test]
    fn quote_normalized_match_preserves_curly_quotes() {
        let content = "const s = \u{201C}hello\u{201D};";
        let search = "const s = \"hello\";";
        let result = find_edit_match(content, search, false);
        match result {
            EditMatchResult::Matched {
                actual_string,
                strategy,
                ..
            } => {
                assert_eq!(strategy, EditMatchStrategy::QuoteNormalized);
                assert_eq!(actual_string, content);
                let normalized = normalize_replacement_for_match(strategy, "const s = \"world\";");
                let styled = preserve_quote_style(search, &actual_string, &normalized);
                assert_eq!(styled, "const s = \u{201C}world\u{201D};");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn line_number_prefix_and_escape_and_unicode_layers() {
        let content = "line1\nline2\nline3";
        let search = "1\tline1\n2\tline2\n3\tline3";
        match find_edit_match(content, search, false) {
            EditMatchResult::Matched {
                actual_string,
                strategy,
                ..
            } => {
                assert_eq!(strategy, EditMatchStrategy::LineNumberPrefixStripped);
                assert_eq!(actual_string, content);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            strip_read_line_number_prefixes("1: a\n2\tb").as_deref(),
            Some("a\nb")
        );
        assert_eq!(strip_read_line_number_prefixes("1: a\nplain"), None);

        // Escape normalized: visible escapes in old_string.
        let escaped_content = "a\n\tb";
        match find_edit_match(escaped_content, "a\\n\\tb", false) {
            EditMatchResult::Matched { strategy, .. } => {
                assert_eq!(strategy, EditMatchStrategy::EscapeNormalized);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            normalize_replacement_for_match(EditMatchStrategy::EscapeNormalized, "x\\ny"),
            "x\ny"
        );

        // Unicode escape normalized: \uXXXX matches real char.
        match find_edit_match("hello \u{4e16}\u{754c}", "hello \\u4e16\\u754c", false) {
            EditMatchResult::Matched {
                actual_string,
                strategy,
                ..
            } => {
                assert_eq!(strategy, EditMatchStrategy::UnicodeEscapeNormalized);
                assert_eq!(actual_string, "hello \u{4e16}\u{754c}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn line_trimmed_and_indentation_flexible_layers() {
        let content = "  alpha  \n  beta  \n";
        match find_edit_match(content, "alpha\nbeta", false) {
            EditMatchResult::Matched {
                strategy,
                actual_string,
                ..
            } => {
                assert_eq!(strategy, EditMatchStrategy::LineTrimmed);
                assert_eq!(actual_string, "  alpha  \n  beta  ");
            }
            other => panic!("unexpected {other:?}"),
        }

        let indented = "    if (a) {\n        doIt();\n    }";
        match find_edit_match(indented, "if (a) {\n  doIt();\n}", false) {
            EditMatchResult::Matched {
                strategy,
                actual_string,
                ..
            } => {
                // LineTrimmed runs before IndentationFlexible upstream and catches
                // indentation-only differences as well.
                assert_eq!(strategy, EditMatchStrategy::LineTrimmed);
                assert_eq!(actual_string, indented);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn block_anchor_matches_with_minor_middle_change_and_is_skipped_when_replace_all() {
        let content = "function f() {\n  const a = 1;\n  return a;\n}";
        let search = "function f() {\n  const a = 2;\n  return a;\n}";
        match find_edit_match(content, search, false) {
            EditMatchResult::Matched { strategy, .. } => {
                assert_eq!(strategy, EditMatchStrategy::BlockAnchor);
            }
            other => panic!("unexpected {other:?}"),
        }
        // Broad matchers are disallowed for replace_all.
        assert_eq!(
            find_edit_match(content, search, true),
            EditMatchResult::NotFound
        );
    }

    #[test]
    fn ambiguous_normalized_candidates() {
        let content = "\u{201C}a\u{201D} and \"a\"";
        let result = find_edit_match(content, "\"a\"", false);
        // Exact matches the straight-quote occurrence first, so force ambiguity via quote mismatch.
        assert!(matches!(
            result,
            EditMatchResult::Matched {
                strategy: EditMatchStrategy::Exact,
                ..
            }
        ));

        let content2 = "\u{201C}a\u{201D} and \u{201C}a\u{201D}";
        let result2 = find_edit_match(content2, "\"a\"", false);
        // Both normalized candidates share the same value (curly text), so unique values = 1.
        assert!(matches!(
            result2,
            EditMatchResult::Matched {
                candidate_count: 2,
                ..
            }
        ));

        let content3 = "\u{201C}a\u{201D} and \u{201D}a\u{201D}";
        let result3 = find_edit_match(content3, "\"a\"", false);
        // Both normalize to "a" but the original spans differ, so ambiguous.
        assert!(matches!(
            result3,
            EditMatchResult::Ambiguous {
                candidate_count: 2,
                ..
            }
        ));
    }

    #[test]
    fn curly_single_quotes_apostrophe_handling() {
        let styled = apply_curly_single_quotes("it's 'quoted'");
        assert_eq!(styled, "it\u{2019}s \u{2018}quoted\u{2019}");
    }

    #[test]
    fn levenshtein_basic() {
        let a: Vec<char> = "kitten".chars().collect();
        let b: Vec<char> = "sitting".chars().collect();
        assert_eq!(levenshtein_distance(&a, &b), 3);
    }
}
