//! Output parsers for git CLI commands (mirrors upstream `gitCliHelpers.ts`,
//! `gitCliRepo.ts` parsing logic and `gitCheckpointHelpers.ts`).

use std::cmp::Ordering;

use witcode_rpc::Error;

use crate::command::GitCommandResult;
use crate::config::normalize_git_path;
use crate::error::plain_error;
use crate::ordered::OrderedMap;
use crate::types::{
    GitBranchMutationIssue, GitBranchMutationIssueCode, GitChangeKind, GitCommitGraphCommit,
    GitCommitGraphRef, GitCommitGraphRefKind, GitHeadRefType, GitLocalBranch,
};

// ── Command result helpers ──────────────────────────────────────────────────

pub fn to_result_message(result: &GitCommandResult) -> String {
    let stderr = result.stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_owned();
    }
    let stdout = result.stdout.trim();
    if !stdout.is_empty() {
        return stdout.to_owned();
    }
    match result.exit_code {
        Some(code) => format!("exitCode={code}"),
        None => "exitCode=null".to_owned(),
    }
}

pub fn ensure_git_command_succeeded(
    label: &str,
    result: &GitCommandResult,
    allowed_exit_codes: &[i32],
) -> Result<(), Error> {
    if result.timed_out {
        return Err(plain_error(format!(
            "{label} timed out after {}ms (elapsed={}ms)",
            result.timeout_ms, result.duration_ms
        )));
    }
    if result.output_truncated {
        return Err(plain_error(format!("{label} output exceeded limit")));
    }
    if let Some(code) = result.exit_code {
        if allowed_exit_codes.contains(&code) {
            return Ok(());
        }
    }
    Err(plain_error(format!(
        "{label} failed: {}",
        to_result_message(result)
    )))
}

pub fn is_not_repository_result(result: &GitCommandResult) -> bool {
    let stderr = result.stderr.to_lowercase();
    stderr.contains("not a git repository") || stderr.contains("outside repository")
}

pub fn is_missing_working_directory_result(result: &GitCommandResult) -> bool {
    let stderr = result.stderr.to_lowercase();
    (result.exit_code == Some(-2) && stderr.contains("enoent"))
        || stderr.contains("unable to read current working directory")
        || stderr.contains("no such file or directory")
}

// ── Status porcelain v2 ─────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct GitStatusEntry {
    pub path: String,
    pub original_path: Option<String>,
    pub kind: GitChangeKind,
    pub x: Option<String>,
    pub y: Option<String>,
    pub is_untracked: bool,
    pub is_conflicted: bool,
}

#[derive(Debug, Clone)]
pub struct ParsedStatus {
    pub branch_name: Option<String>,
    pub tracking_branch_name: Option<String>,
    pub head_ref_type: GitHeadRefType,
    pub ahead: i64,
    pub behind: i64,
    pub entries: Vec<GitStatusEntry>,
}

fn infer_kind_from_status_code(status_code: &str) -> GitChangeKind {
    match status_code {
        "A" | "?" => GitChangeKind::Added,
        "D" => GitChangeKind::Deleted,
        "R" | "C" => GitChangeKind::Renamed,
        _ => GitChangeKind::Modified,
    }
}

fn parse_branch_ahead_behind(value: &str) -> (i64, i64) {
    let mut ahead = 0;
    let mut behind = 0;
    for token in value.split_whitespace() {
        if let Some(rest) = token.strip_prefix('+') {
            if let Ok(parsed) = rest.parse::<i64>() {
                ahead = parsed;
            }
        } else if let Some(rest) = token.strip_prefix('-') {
            if let Ok(parsed) = rest.parse::<i64>() {
                behind = parsed;
            }
        }
    }
    (ahead, behind)
}

fn take_token(input: &str) -> Option<(&str, &str)> {
    if input.is_empty() {
        return None;
    }
    match input.find(' ') {
        Some(index) => Some((&input[..index], &input[index + 1..])),
        None => Some((input, "")),
    }
}

/// Parses `git status --porcelain=v2 --branch -z` output.
pub fn parse_status_porcelain(stdout: &str) -> ParsedStatus {
    let records: Vec<&str> = stdout
        .split('\0')
        .filter(|record| !record.is_empty())
        .collect();
    let mut entries: Vec<GitStatusEntry> = Vec::new();
    let mut branch_name: Option<String> = None;
    let mut tracking_branch_name: Option<String> = None;
    let mut head_ref_type = GitHeadRefType::Branch;
    let mut ahead = 0;
    let mut behind = 0;

    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        if let Some(rest) = record.strip_prefix("# branch.head ") {
            if rest == "(detached)" {
                branch_name = None;
                head_ref_type = GitHeadRefType::Detached;
            } else {
                branch_name = Some(rest.to_owned());
                head_ref_type = GitHeadRefType::Branch;
            }
            index += 1;
            continue;
        }
        if let Some(rest) = record.strip_prefix("# branch.upstream ") {
            tracking_branch_name = Some(rest.to_owned());
            index += 1;
            continue;
        }
        if let Some(rest) = record.strip_prefix("# branch.ab ") {
            let parsed = parse_branch_ahead_behind(rest);
            ahead = parsed.0;
            behind = parsed.1;
            index += 1;
            continue;
        }
        if record.starts_with("# ") {
            index += 1;
            continue;
        }
        if let Some(path) = record.strip_prefix("? ") {
            entries.push(GitStatusEntry {
                path: normalize_git_path(path),
                original_path: None,
                kind: GitChangeKind::Added,
                x: None,
                y: Some("?".to_owned()),
                is_untracked: true,
                is_conflicted: false,
            });
            index += 1;
            continue;
        }
        if let Some(rest) = record.strip_prefix("1 ") {
            if let Some((xy, remainder)) = take_token(rest) {
                if xy.len() == 2 {
                    let mut cursor = remainder;
                    let mut valid = true;
                    for _ in 0..6 {
                        match take_token(cursor) {
                            Some((_, next)) => cursor = next,
                            None => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    if valid && !cursor.is_empty() {
                        let x_byte = xy.as_bytes()[0] as char;
                        let y_byte = xy.as_bytes()[1] as char;
                        let code = if x_byte != '.' {
                            x_byte.to_string()
                        } else {
                            y_byte.to_string()
                        };
                        entries.push(GitStatusEntry {
                            path: normalize_git_path(cursor),
                            original_path: None,
                            kind: infer_kind_from_status_code(&code),
                            x: Some(x_byte.to_string()),
                            y: Some(y_byte.to_string()),
                            is_untracked: false,
                            is_conflicted: false,
                        });
                    }
                }
            }
            index += 1;
            continue;
        }
        if let Some(rest) = record.strip_prefix("2 ") {
            let mut parsed_entry = None;
            if let Some((xy, remainder)) = take_token(rest) {
                if xy.len() == 2 {
                    let mut cursor = remainder;
                    let mut valid = true;
                    for _ in 0..7 {
                        match take_token(cursor) {
                            Some((_, next)) => cursor = next,
                            None => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    if valid && !cursor.is_empty() {
                        let original = records
                            .get(index + 1)
                            .filter(|value| !value.is_empty())
                            .map(|value| normalize_git_path(value));
                        let x_byte = xy.as_bytes()[0] as char;
                        let y_byte = xy.as_bytes()[1] as char;
                        parsed_entry = Some(GitStatusEntry {
                            path: normalize_git_path(cursor),
                            original_path: original,
                            kind: GitChangeKind::Renamed,
                            x: Some(x_byte.to_string()),
                            y: Some(y_byte.to_string()),
                            is_untracked: false,
                            is_conflicted: false,
                        });
                    }
                }
            }
            if let Some(entry) = parsed_entry {
                entries.push(entry);
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if let Some(rest) = record.strip_prefix("u ") {
            if let Some((xy, remainder)) = take_token(rest) {
                if xy.len() == 2 {
                    let mut cursor = remainder;
                    let mut valid = true;
                    for _ in 0..8 {
                        match take_token(cursor) {
                            Some((_, next)) => cursor = next,
                            None => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    if valid && !cursor.is_empty() {
                        let x_byte = xy.as_bytes()[0] as char;
                        let y_byte = xy.as_bytes()[1] as char;
                        entries.push(GitStatusEntry {
                            path: normalize_git_path(cursor),
                            original_path: None,
                            kind: GitChangeKind::Modified,
                            x: Some(x_byte.to_string()),
                            y: Some(y_byte.to_string()),
                            is_untracked: false,
                            is_conflicted: true,
                        });
                    }
                }
            }
            index += 1;
            continue;
        }
        index += 1;
    }

    ParsedStatus {
        branch_name,
        tracking_branch_name,
        head_ref_type,
        ahead,
        behind,
        entries,
    }
}

// ── Numstat / shortstat ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineStat {
    pub added: i64,
    pub removed: i64,
    pub kind: Option<GitChangeKind>,
    pub original_path: Option<String>,
}

fn parse_numstat_value(value: &str) -> i64 {
    if value == "-" {
        return 0;
    }
    value.parse::<i64>().unwrap_or(0)
}

/// Parses `git diff --numstat -z` output.
pub fn parse_numstat(stdout: &str) -> OrderedMap<LineStat> {
    let records: Vec<&str> = stdout.split('\0').collect();
    let mut stats = OrderedMap::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        if record.is_empty() {
            index += 1;
            continue;
        }
        let fields: Vec<&str> = record.split('\t').collect();
        if fields.len() < 3 {
            index += 1;
            continue;
        }
        let added = parse_numstat_value(fields[0]);
        let removed = parse_numstat_value(fields[1]);
        let path_field = fields[2..].join("\t");
        if !path_field.is_empty() {
            stats.insert(
                normalize_git_path(&path_field),
                LineStat {
                    added,
                    removed,
                    kind: None,
                    original_path: None,
                },
            );
            index += 1;
            continue;
        }
        let original_path = records.get(index + 1).copied().unwrap_or("");
        let renamed_path = records.get(index + 2).copied().unwrap_or("");
        index += 3;
        if renamed_path.is_empty() {
            continue;
        }
        stats.insert(
            normalize_git_path(renamed_path),
            LineStat {
                added,
                removed,
                kind: Some(GitChangeKind::Renamed),
                original_path: Some(normalize_git_path(original_path)),
            },
        );
    }
    stats
}

/// Keeps only complete `-z` records when output was truncated.
pub fn drop_incomplete_numstat_record(stdout: &str) -> &str {
    match stdout.rfind('\0') {
        Some(index) => &stdout[..=index],
        None => "",
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shortstat {
    pub files: i64,
    pub added: i64,
    pub removed: i64,
}

/// Parses the single `git diff --shortstat` line.
pub fn parse_shortstat(stdout: &str) -> Shortstat {
    let mut result = Shortstat::default();
    let tokens: Vec<&str> = stdout.split_whitespace().collect();
    let mut index = 0;
    while index + 1 < tokens.len() {
        if let Ok(count) = tokens[index].parse::<i64>() {
            let next = tokens[index + 1];
            if next == "files" || next == "file" {
                let after = tokens.get(index + 2).copied().unwrap_or("");
                if after.trim_end_matches(',').starts_with("changed") {
                    result.files = count;
                }
            } else if next.starts_with("insertion") && next.contains("(+)") {
                result.added = count;
            } else if next.starts_with("deletion") && next.contains("(-)") {
                result.removed = count;
            }
        }
        index += 1;
    }
    result
}

pub fn infer_kind_from_numstat(stat: &LineStat) -> GitChangeKind {
    if let Some(kind) = stat.kind {
        return kind;
    }
    if stat.added > 0 && stat.removed == 0 {
        return GitChangeKind::Added;
    }
    if stat.removed > 0 && stat.added == 0 {
        return GitChangeKind::Deleted;
    }
    GitChangeKind::Modified
}

// ── Git config ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedConfigValue {
    pub scope: Option<String>,
    pub source: Option<String>,
    pub value: Option<String>,
}

pub fn parse_git_config_value(result: &GitCommandResult) -> Result<ParsedConfigValue, Error> {
    if result.exit_code == Some(1) {
        return Ok(ParsedConfigValue::default());
    }
    ensure_git_command_succeeded("git config", result, &[0])?;
    let mut line = result.stdout.as_str();
    if let Some(stripped) = line.strip_suffix('\n') {
        line = stripped;
        if let Some(stripped_cr) = line.strip_suffix('\r') {
            line = stripped_cr;
        }
    }
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.len() < 3 {
        return Ok(ParsedConfigValue {
            scope: None,
            source: None,
            value: if line.is_empty() {
                None
            } else {
                Some(line.to_owned())
            },
        });
    }
    let value = parts[2..].join("\t");
    Ok(ParsedConfigValue {
        scope: Some(parts[0].to_owned()),
        source: Some(parts[1].to_owned()),
        value: if value.is_empty() { None } else { Some(value) },
    })
}

// ── Branch mutation issues ──────────────────────────────────────────────────

pub fn to_invalid_branch_name_issue(detail: Option<&str>) -> GitBranchMutationIssue {
    let trimmed = detail.map(str::trim).filter(|value| !value.is_empty());
    GitBranchMutationIssue {
        code: GitBranchMutationIssueCode::InvalidBranchName,
        message: "Branch name is invalid.".to_owned(),
        paths: None,
        detail: trimmed.map(str::to_owned),
    }
}

fn extract_indented_paths<F: Fn(&str) -> bool>(lines: &[String], header_matches: F) -> Vec<String> {
    let Some(header_index) = lines
        .iter()
        .position(|line| header_matches(&line.to_lowercase()))
    else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for line in lines.iter().skip(header_index + 1) {
        if line.is_empty() {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            break;
        }
        let value = line.trim();
        if !value.is_empty() {
            paths.push(normalize_git_path(value));
        }
    }
    paths
}

fn is_tracked_overwrite_header(line: &str) -> bool {
    let tracked = "your local changes to the following files would be overwritten by";
    line.contains(&format!("{tracked} checkout")) || line.contains(&format!("{tracked} switch"))
}

fn is_untracked_overwrite_header(line: &str) -> bool {
    let untracked = "the following untracked working tree files would be overwritten by";
    line.contains(&format!("{untracked} checkout")) || line.contains(&format!("{untracked} switch"))
}

pub fn parse_git_branch_mutation_issues(result: &GitCommandResult) -> Vec<GitBranchMutationIssue> {
    let detail = {
        let stderr = result.stderr.trim();
        if !stderr.is_empty() {
            Some(stderr.to_owned())
        } else {
            let stdout = result.stdout.trim();
            if !stdout.is_empty() {
                Some(stdout.to_owned())
            } else {
                None
            }
        }
    };
    let normalized_text = detail.clone().unwrap_or_default().replace("\r\n", "\n");
    let lines: Vec<String> = normalized_text
        .split('\n')
        .map(|line| line.trim_end().to_owned())
        .collect();
    let normalized_detail = detail.as_deref().unwrap_or("").to_lowercase();

    let tracked_paths = extract_indented_paths(&lines, is_tracked_overwrite_header);
    if !tracked_paths.is_empty() {
        return vec![GitBranchMutationIssue {
            code: GitBranchMutationIssueCode::TrackedChangesWouldBeOverwritten,
            message: "Tracked changes would be overwritten by switching branches.".to_owned(),
            paths: Some(tracked_paths),
            detail,
        }];
    }

    let untracked_paths = extract_indented_paths(&lines, is_untracked_overwrite_header);
    if !untracked_paths.is_empty() {
        return vec![GitBranchMutationIssue {
            code: GitBranchMutationIssueCode::UntrackedChangesWouldBeOverwritten,
            message: "Untracked files would be overwritten by switching branches.".to_owned(),
            paths: Some(untracked_paths),
            detail,
        }];
    }

    if normalized_detail.contains("already exists") {
        return vec![GitBranchMutationIssue {
            code: GitBranchMutationIssueCode::BranchAlreadyExists,
            message: "Branch already exists.".to_owned(),
            paths: None,
            detail,
        }];
    }

    if normalized_detail.contains("invalid reference:") {
        return vec![GitBranchMutationIssue {
            code: GitBranchMutationIssueCode::TargetBranchNotFound,
            message: "Target branch was not found.".to_owned(),
            paths: None,
            detail,
        }];
    }

    if normalized_detail.contains("is already used by worktree at") {
        return vec![GitBranchMutationIssue {
            code: GitBranchMutationIssueCode::BranchInOtherWorktree,
            message: "Branch is already checked out in another worktree.".to_owned(),
            paths: None,
            detail,
        }];
    }

    if normalized_detail.contains("resolve your current index first") {
        return vec![GitBranchMutationIssue {
            code: GitBranchMutationIssueCode::ConflictsPresent,
            message: "Repository still has unresolved conflicts.".to_owned(),
            paths: None,
            detail,
        }];
    }

    let operation_in_progress = [
        "cannot switch branch while merging",
        "cannot switch branch while rebasing",
        "cannot switch branch while cherry-picking",
        "cannot switch branch while reverting",
        "cannot switch branch while bisecting",
    ]
    .iter()
    .any(|pattern| normalized_detail.contains(pattern));
    if operation_in_progress
        || normalized_detail.contains("you have not concluded your merge")
        || normalized_detail.contains("rebase in progress")
    {
        return vec![GitBranchMutationIssue {
            code: GitBranchMutationIssueCode::OperationInProgress,
            message: "Another Git operation is still in progress.".to_owned(),
            paths: None,
            detail,
        }];
    }

    vec![GitBranchMutationIssue {
        code: GitBranchMutationIssueCode::Unknown,
        message: "Git could not complete the branch operation.".to_owned(),
        paths: None,
        detail,
    }]
}

// ── Local branches ──────────────────────────────────────────────────────────

fn locale_compare(left: &str, right: &str) -> Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

pub fn parse_branch_ref_records(
    stdout: &str,
    current_branch_name: Option<&str>,
) -> Vec<GitLocalBranch> {
    let normalized = stdout.replace("\r\n", "\n");
    let mut branches: Vec<GitLocalBranch> = Vec::new();
    for line in normalized.split('\n') {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\0').collect();
        let name = fields.first().copied().unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let upstream = fields.get(1).copied().unwrap_or("");
        let commit_hash = fields.get(2).copied().unwrap_or("");
        let commit_timestamp = fields.get(3).copied().unwrap_or("");
        let timestamp_ms = commit_timestamp
            .parse::<i64>()
            .ok()
            .map(|seconds| seconds * 1000);
        branches.push(GitLocalBranch {
            name: name.to_owned(),
            is_current: current_branch_name == Some(name),
            upstream_name: if upstream.is_empty() {
                None
            } else {
                Some(upstream.to_owned())
            },
            commit_hash: if commit_hash.is_empty() {
                None
            } else {
                Some(commit_hash.to_owned())
            },
            commit_timestamp_ms: timestamp_ms,
        });
    }
    branches.sort_by(|left, right| {
        if left.is_current != right.is_current {
            return if left.is_current {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let left_timestamp = left.commit_timestamp_ms.unwrap_or(i64::MIN);
        let right_timestamp = right.commit_timestamp_ms.unwrap_or(i64::MIN);
        if left_timestamp != right_timestamp {
            return right_timestamp.cmp(&left_timestamp);
        }
        locale_compare(&left.name, &right.name)
    });
    branches
}

// ── Commit graph ────────────────────────────────────────────────────────────

fn add_git_graph_ref(refs: &mut Vec<GitCommitGraphRef>, candidate: GitCommitGraphRef) {
    if refs
        .iter()
        .any(|existing| existing.kind == candidate.kind && existing.name == candidate.name)
    {
        return;
    }
    refs.push(candidate);
}

fn parse_git_graph_decoration_ref(raw: &str) -> Option<GitCommitGraphRef> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "HEAD" {
        return Some(GitCommitGraphRef {
            name: "HEAD".to_owned(),
            kind: GitCommitGraphRefKind::Head,
        });
    }
    if let Some(tag_ref) = trimmed.strip_prefix("tag: ") {
        let tag_ref = tag_ref.trim();
        let name = tag_ref.strip_prefix("refs/tags/").unwrap_or(tag_ref);
        if name.is_empty() {
            return None;
        }
        return Some(GitCommitGraphRef {
            name: name.to_owned(),
            kind: GitCommitGraphRefKind::Tag,
        });
    }
    if let Some(name) = trimmed.strip_prefix("refs/heads/") {
        if name.is_empty() {
            return None;
        }
        return Some(GitCommitGraphRef {
            name: name.to_owned(),
            kind: GitCommitGraphRefKind::Branch,
        });
    }
    if let Some(name) = trimmed.strip_prefix("refs/remotes/") {
        if name.is_empty() {
            return None;
        }
        return Some(GitCommitGraphRef {
            name: name.to_owned(),
            kind: GitCommitGraphRefKind::Remote,
        });
    }
    if let Some(name) = trimmed.strip_prefix("refs/tags/") {
        if name.is_empty() {
            return None;
        }
        return Some(GitCommitGraphRef {
            name: name.to_owned(),
            kind: GitCommitGraphRefKind::Tag,
        });
    }
    Some(GitCommitGraphRef {
        name: trimmed.to_owned(),
        kind: if trimmed.contains('/') {
            GitCommitGraphRefKind::Remote
        } else {
            GitCommitGraphRefKind::Branch
        },
    })
}

fn parse_git_graph_refs(raw_decorations: &str) -> Vec<GitCommitGraphRef> {
    let mut refs: Vec<GitCommitGraphRef> = Vec::new();
    for raw_decoration in raw_decorations.split(',') {
        let decoration = raw_decoration.trim();
        if decoration.is_empty() {
            continue;
        }
        if let Some(pointed) = decoration.strip_prefix("HEAD -> ") {
            add_git_graph_ref(
                &mut refs,
                GitCommitGraphRef {
                    name: "HEAD".to_owned(),
                    kind: GitCommitGraphRefKind::Head,
                },
            );
            if let Some(parsed) = parse_git_graph_decoration_ref(pointed) {
                add_git_graph_ref(&mut refs, parsed);
            }
            continue;
        }
        if let Some(parsed) = parse_git_graph_decoration_ref(decoration) {
            add_git_graph_ref(&mut refs, parsed);
        }
    }
    refs
}

pub fn parse_git_graph_records(stdout: &str) -> Vec<GitCommitGraphCommit> {
    let mut commits = Vec::new();
    for raw_record in stdout.split('\u{1e}') {
        let record = raw_record.trim();
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(6, '\0');
        let hash = fields.next().unwrap_or("");
        let parents = fields.next().unwrap_or("");
        let author_name = fields.next().unwrap_or("");
        let authored_at = fields.next().unwrap_or("");
        let subject = fields.next().unwrap_or("");
        let decorations = fields.next().unwrap_or("");
        if hash.is_empty() {
            continue;
        }
        let timestamp_ms = authored_at
            .parse::<i64>()
            .ok()
            .map(|seconds| seconds * 1000);
        commits.push(GitCommitGraphCommit {
            hash: hash.to_owned(),
            parents: parents
                .split(' ')
                .filter(|parent| !parent.is_empty())
                .map(str::to_owned)
                .collect(),
            refs: parse_git_graph_refs(decorations),
            subject: subject.to_owned(),
            author_name: if author_name.is_empty() {
                None
            } else {
                Some(author_name.to_owned())
            },
            authored_at_ms: timestamp_ms,
        });
    }
    commits
}

// ── Checkpoint parsers ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameStatusEntry {
    pub kind: GitChangeKind,
    pub path: String,
    pub original_path: Option<String>,
}

fn map_name_status_kind(status: &str) -> GitChangeKind {
    match status.as_bytes().first().copied().map(char::from) {
        Some('A') => GitChangeKind::Added,
        Some('D') => GitChangeKind::Deleted,
        Some('R') | Some('C') => GitChangeKind::Renamed,
        _ => GitChangeKind::Modified,
    }
}

pub fn parse_name_status(stdout: &str) -> Vec<NameStatusEntry> {
    let records: Vec<&str> = stdout
        .split('\0')
        .filter(|record| !record.is_empty())
        .collect();
    let mut entries = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let status = records[index];
        let kind = map_name_status_kind(status);
        if kind == GitChangeKind::Renamed {
            let original_path = records.get(index + 1).copied();
            let path = records.get(index + 2).copied();
            index += 3;
            let (Some(original_path), Some(path)) = (original_path, path) else {
                continue;
            };
            entries.push(NameStatusEntry {
                kind,
                original_path: Some(normalize_git_path(original_path)),
                path: normalize_git_path(path),
            });
            continue;
        }
        let path = records.get(index + 1).copied();
        index += 2;
        let Some(path) = path else {
            continue;
        };
        entries.push(NameStatusEntry {
            kind,
            original_path: None,
            path: normalize_git_path(path),
        });
    }
    entries
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddedRemoved {
    pub added: i64,
    pub removed: i64,
}

/// Checkpoint numstat parser: keys both the new and (for renames) original
/// path to the same stat record (mirrors `gitCheckpointHelpers.parseNumstat`).
pub fn parse_checkpoint_numstat(stdout: &str) -> std::collections::HashMap<String, AddedRemoved> {
    let records: Vec<&str> = stdout
        .split('\0')
        .filter(|record| !record.is_empty())
        .collect();
    let mut stats = std::collections::HashMap::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        let fields: Vec<&str> = record.split('\t').collect();
        if fields.len() < 3 {
            index += 1;
            continue;
        }
        let added = parse_numstat_value(fields[0]);
        let removed = parse_numstat_value(fields[1]);
        let path_field = fields[2..].join("\t");
        if !path_field.is_empty() {
            stats.insert(
                normalize_git_path(&path_field),
                AddedRemoved { added, removed },
            );
            index += 1;
            continue;
        }
        let original_path = records.get(index + 1).copied().unwrap_or("");
        let renamed_path = records.get(index + 2).copied().unwrap_or("");
        index += 3;
        if renamed_path.is_empty() {
            continue;
        }
        let stat = AddedRemoved { added, removed };
        stats.insert(normalize_git_path(renamed_path), stat);
        if !original_path.is_empty() {
            stats.insert(normalize_git_path(original_path), stat);
        }
    }
    stats
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitTreeEntry {
    pub mode: String,
    pub kind: String,
    pub object_id: String,
    pub path: String,
}

pub fn parse_ls_tree(stdout: &str) -> std::collections::HashMap<String, GitTreeEntry> {
    let mut entries = std::collections::HashMap::new();
    for record in stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some(tab_index) = record.find('\t') else {
            continue;
        };
        let header: Vec<&str> = record[..tab_index].split(' ').collect();
        if header.len() < 3 {
            continue;
        }
        let path = normalize_git_path(&record[tab_index + 1..]);
        entries.insert(
            path.clone(),
            GitTreeEntry {
                mode: header[0].to_owned(),
                kind: header[1].to_owned(),
                object_id: header[2].to_owned(),
                path,
            },
        );
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_porcelain_v2() {
        let stdout = "# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0? new file.txt\0";
        let parsed = parse_status_porcelain(stdout);
        assert_eq!(parsed.branch_name.as_deref(), Some("main"));
        assert_eq!(parsed.tracking_branch_name.as_deref(), Some("origin/main"));
        assert_eq!(parsed.ahead, 2);
        assert_eq!(parsed.behind, 1);
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].path, "new file.txt");
        assert!(parsed.entries[0].is_untracked);
    }

    #[test]
    fn parses_rename_status_records() {
        let stdout = "2 R. N... 100644 100644 100644 abc abc R100 new.txt\0old.txt\0";
        let parsed = parse_status_porcelain(stdout);
        assert_eq!(parsed.entries.len(), 1);
        let entry = &parsed.entries[0];
        assert_eq!(entry.path, "new.txt");
        assert_eq!(entry.original_path.as_deref(), Some("old.txt"));
        assert_eq!(entry.kind, GitChangeKind::Renamed);
        assert_eq!(entry.x.as_deref(), Some("R"));
    }

    #[test]
    fn parses_shortstat_variants() {
        assert_eq!(
            parse_shortstat(" 3 files changed, 10 insertions(+), 2 deletions(-)\n"),
            Shortstat {
                files: 3,
                added: 10,
                removed: 2
            }
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 1 insertion(+)\n"),
            Shortstat {
                files: 1,
                added: 1,
                removed: 0
            }
        );
        assert_eq!(parse_shortstat(""), Shortstat::default());
    }

    #[test]
    fn parses_numstat_renames() {
        let stdout = "1\t2\tsrc/a.rs\0".to_owned() + "3\t4\t\0old.rs\0new.rs\0";
        let stats = parse_numstat(&stdout);
        assert_eq!(stats.get("src/a.rs").unwrap().added, 1);
        let renamed = stats.get("new.rs").unwrap();
        assert_eq!(renamed.original_path.as_deref(), Some("old.rs"));
        assert_eq!(renamed.kind, Some(GitChangeKind::Renamed));
    }
}
