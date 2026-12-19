//! Structured patch generation using the `similar` crate.
//! Mirrors `core/src/tool/diff.ts` (`structuredPatch` with 3 context lines).

use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};

const CONTEXT_LINES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffHunk {
    pub old_start: i64,
    pub old_lines: i64,
    pub new_start: i64,
    pub new_lines: i64,
    pub lines: Vec<String>,
}

pub fn create_structured_patch(old_content: &str, new_content: &str) -> Vec<DiffHunk> {
    if old_content == new_content {
        return Vec::new();
    }
    let diff = TextDiff::from_lines(old_content, new_content);
    let groups = diff.grouped_ops(CONTEXT_LINES);
    let mut hunks = Vec::with_capacity(groups.len());
    for group in groups {
        if group.is_empty() {
            continue;
        }
        let first = &group[0];
        let last = &group[group.len() - 1];
        let old_range_start = first.old_range().start;
        let old_range_end = last.old_range().end;
        let new_range_start = first.new_range().start;
        let new_range_end = last.new_range().end;
        let old_lines = (old_range_end - old_range_start) as i64;
        let new_lines = (new_range_end - new_range_start) as i64;
        let old_start = if old_lines == 0 {
            old_range_start as i64
        } else {
            old_range_start as i64 + 1
        };
        let new_start = if new_lines == 0 {
            new_range_start as i64
        } else {
            new_range_start as i64 + 1
        };
        let mut lines = Vec::new();
        for op in &group {
            for change in diff.iter_changes(op) {
                let prefix = match change.tag() {
                    ChangeTag::Equal => ' ',
                    ChangeTag::Delete => '-',
                    ChangeTag::Insert => '+',
                };
                let raw = change.value();
                let value = raw
                    .strip_suffix('\n')
                    .map(|v| v.strip_suffix('\r').unwrap_or(v))
                    .unwrap_or(raw);
                lines.push(format!("{prefix}{value}"));
            }
        }
        hunks.push(DiffHunk {
            old_start,
            old_lines,
            new_start,
            new_lines,
            lines,
        });
    }
    hunks
}

pub fn count_patch_lines(hunks: &[DiffHunk]) -> (usize, usize) {
    let mut additions = 0;
    let mut deletions = 0;
    for hunk in hunks {
        for line in &hunk.lines {
            if line.starts_with('+') {
                additions += 1;
            } else if line.starts_with('-') {
                deletions += 1;
            }
        }
    }
    (additions, deletions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_content_produces_no_hunks() {
        assert!(create_structured_patch("a\nb\n", "a\nb\n").is_empty());
    }

    #[test]
    fn single_line_change_hunk_fields() {
        let hunks = create_structured_patch("a\nb\nc\n", "a\nB\nc\n");
        assert_eq!(hunks.len(), 1);
        let hunk = &hunks[0];
        assert_eq!(hunk.old_start, 1);
        assert_eq!(hunk.old_lines, 3);
        assert_eq!(hunk.new_start, 1);
        assert_eq!(hunk.new_lines, 3);
        assert_eq!(hunk.lines, vec![" a", "-b", "+B", " c"]);
        assert_eq!(count_patch_lines(&hunks), (1, 1));
    }

    #[test]
    fn creation_hunk_has_zero_old_lines() {
        let hunks = create_structured_patch("", "x\ny\n");
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old_start, 0);
        assert_eq!(hunks[0].old_lines, 0);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(hunks[0].new_lines, 2);
        assert_eq!(hunks[0].lines, vec!["+x", "+y"]);
    }

    #[test]
    fn separates_distant_changes_into_multiple_hunks() {
        let old = (1..=20)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut new_lines: Vec<String> = old.split('\n').map(str::to_string).collect();
        new_lines[1] = "changed2".into();
        new_lines[17] = "changed18".into();
        let new = new_lines.join("\n");
        let hunks = create_structured_patch(&old, &new);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[1].old_start, 15);
    }
}
