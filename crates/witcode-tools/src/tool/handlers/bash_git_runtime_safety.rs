//! Git runtime-context safety checks for read-only classification.
//! Ported from `core/src/tool/handlers/bash-git-runtime-safety.ts`.
//!
//! Running `git` in an untrusted working tree can execute hooks/config from
//! agent-writable directories. These helpers classify whether the current
//! directory tree is a normal checkout whose `.git` metadata is trusted.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

const MAX_GITDIR_FILE_BYTES: u64 = 32 * 1024;

static HEAD_REF_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ref:[ \t]*refs/").unwrap());
static HEAD_SHA_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}([0-9a-f]{24})?[ \t\n\r]*$").unwrap());

fn normalized_simple_command_name(argv: &[String]) -> Option<&str> {
    let mut words: &[String] = argv;
    loop {
        let first = words.first().map(String::as_str)?;
        match first {
            "command" => {
                let mut index = 1usize;
                while words.get(index).is_some_and(|w| {
                    !w.is_empty() && w[1..].chars().all(|c| c == 'p') && w.starts_with('-')
                }) {
                    index += 1;
                }
                if words.get(index).map(String::as_str) == Some("--") {
                    index += 1;
                }
                if index >= words.len() || words.get(index).is_some_and(|w| w.starts_with('-')) {
                    return words.first().map(String::as_str);
                }
                words = &words[index..];
            }
            "builtin" => {
                let index = if words.get(1).map(String::as_str) == Some("--") {
                    2
                } else {
                    1
                };
                if index >= words.len() {
                    return words.first().map(String::as_str);
                }
                words = &words[index..];
            }
            "noglob" => {
                if words.len() <= 1 {
                    return words.first().map(String::as_str);
                }
                words = &words[1..];
            }
            _ => return Some(first),
        }
    }
}

pub fn analysis_contains_git_command(commands: &[&[String]]) -> bool {
    commands
        .iter()
        .any(|argv| normalized_simple_command_name(argv) == Some("git"))
}

pub fn analysis_contains_directory_change(commands: &[&[String]]) -> bool {
    commands.iter().any(|argv| {
        matches!(
            normalized_simple_command_name(argv),
            Some("cd") | Some("pushd") | Some("popd") | Some("chdir")
        )
    })
}

pub fn analysis_contains_git_and_directory_change(commands: &[&[String]]) -> bool {
    let has_git = analysis_contains_git_command(commands);
    let has_directory_change = analysis_contains_directory_change(commands);
    has_git && has_directory_change
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitDirectoryState {
    None,
    Trusted,
    Unsafe,
}

/// Whether running git in `working_directory` may execute untrusted hooks/config.
pub fn is_git_runtime_context_unsafe(working_directory: Option<&str>) -> bool {
    let Some(cwd) = working_directory else {
        return false;
    };
    let cwd_path = Path::new(cwd);
    let Some(cwd_canonical) = canonical_path(cwd_path) else {
        return true;
    };
    let cwd_dot_git = classify_dot_git_directory(cwd_path, &cwd_canonical);
    if cwd_dot_git == GitDirectoryState::Trusted {
        return false;
    }
    if cwd_dot_git == GitDirectoryState::Unsafe {
        return true;
    }
    let mut current: PathBuf = cwd_path.to_path_buf();
    loop {
        if has_bare_git_indicators(&current) {
            return true;
        }
        let parent = match current.parent() {
            Some(parent) if parent != current.as_path() => parent.to_path_buf(),
            _ => return false,
        };
        let parent_state = classify_dot_git_directory(&parent, &cwd_canonical);
        if parent_state == GitDirectoryState::Trusted {
            return false;
        }
        if parent_state == GitDirectoryState::Unsafe {
            return true;
        }
        current = parent;
    }
}

fn is_link_like(meta: &fs::Metadata) -> bool {
    crate::paths::is_link_like(meta)
}

fn classify_dot_git_directory(directory: &Path, cwd_canonical: &str) -> GitDirectoryState {
    let dot_git_path = directory.join(".git");
    let dot_git_stat = match fs::symlink_metadata(&dot_git_path) {
        Ok(stat) => stat,
        Err(_) => return GitDirectoryState::None,
    };
    let file_type = dot_git_stat.file_type();
    if is_link_like(&dot_git_stat) {
        let target = read_link_target(&dot_git_path, directory);
        return match target {
            Some(target) => classify_git_dir_target(&target, cwd_canonical),
            None => GitDirectoryState::Unsafe,
        };
    }
    if file_type.is_file() {
        if dot_git_stat.len() > MAX_GITDIR_FILE_BYTES {
            return GitDirectoryState::Unsafe;
        }
        let content = match fs::read(&dot_git_path) {
            Ok(bytes) => bytes,
            Err(_) => return GitDirectoryState::None,
        };
        if content.contains(&0) {
            return GitDirectoryState::Unsafe;
        }
        let content = String::from_utf8_lossy(&content);
        let Some(rest) = content.strip_prefix("gitdir: ") else {
            return GitDirectoryState::None;
        };
        let target_text = rest.trim_end_matches(['\r', '\n']);
        let target_path = {
            let target = Path::new(target_text);
            if target.is_absolute() {
                target.to_path_buf()
            } else {
                directory.join(target)
            }
        };
        return classify_git_dir_target(&target_path, cwd_canonical);
    }
    if file_type.is_dir() {
        return if has_trusted_git_directory(&dot_git_path) {
            GitDirectoryState::Trusted
        } else {
            GitDirectoryState::None
        };
    }
    GitDirectoryState::None
}

fn classify_git_dir_target(target: &Path, cwd_canonical: &str) -> GitDirectoryState {
    let Some(target_canonical) = canonical_path(target) else {
        return GitDirectoryState::Unsafe;
    };
    if path_is_same_or_inside(&target_canonical, cwd_canonical) {
        return GitDirectoryState::Unsafe;
    }
    if !path_has_git_segment(&target_canonical) {
        return GitDirectoryState::Unsafe;
    }
    if has_valid_git_head(Path::new(&target_canonical)) {
        GitDirectoryState::Trusted
    } else {
        GitDirectoryState::None
    }
}

fn read_link_target(path: &Path, directory: &Path) -> Option<PathBuf> {
    let target = fs::read_link(path).ok()?;
    if target.is_absolute() {
        Some(target)
    } else {
        Some(directory.join(target))
    }
}

fn has_trusted_git_directory(directory: &Path) -> bool {
    if !has_valid_git_head(directory) {
        return false;
    }
    for child in ["objects", "refs"] {
        let child_path = directory.join(child);
        let Ok(meta) = fs::metadata(&child_path) else {
            return false;
        };
        if !meta.is_dir() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return false;
            }
        }
    }
    fs::metadata(directory.join("commondir")).is_err()
}

fn has_valid_git_head(directory: &Path) -> bool {
    let head_path = directory.join("HEAD");
    let Ok(head_stat) = fs::symlink_metadata(&head_path) else {
        return false;
    };
    if !head_stat.file_type().is_file() || head_stat.len() > 4096 {
        return false;
    }
    let Ok(bytes) = fs::read(&head_path) else {
        return false;
    };
    let head = String::from_utf8_lossy(&bytes);
    let head: String = head.chars().take(255).collect();
    HEAD_REF_PATTERN.is_match(&head) || HEAD_SHA_PATTERN.is_match(&head)
}

fn has_bare_git_indicators(directory: &Path) -> bool {
    let head_path = directory.join("HEAD");
    if let Ok(head) = fs::symlink_metadata(&head_path) {
        if head.file_type().is_file() || is_link_like(&head) {
            return true;
        }
    }
    ["objects", "refs"]
        .iter()
        .any(|child| fs::metadata(directory.join(child)).is_ok())
}

fn normalize_canonical_path(path: &Path) -> String {
    let text = path.to_string_lossy().to_string();
    let text = strip_verbatim(&text);
    text.replace('\\', "/")
        .nfc()
        .collect::<String>()
        .to_lowercase()
}

fn strip_verbatim(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        return rest;
    }
    path
}

fn canonical_path(path: &Path) -> Option<String> {
    let resolved = fs::canonicalize(path).ok()?;
    Some(normalize_canonical_path(&resolved))
}

fn path_is_same_or_inside(path: &str, base: &str) -> bool {
    let normalized_base = if base.ends_with('/') {
        base.to_string()
    } else {
        format!("{base}/")
    };
    path == base || path.starts_with(&normalized_base)
}

fn path_has_git_segment(path: &str) -> bool {
    path.split(['\\', '/'])
        .any(|segment| segment.eq_ignore_ascii_case(".git"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_simple_command_names() {
        let argv = |parts: &[&str]| parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert_eq!(
            normalized_simple_command_name(&argv(&["command", "-p", "git", "status"])),
            Some("git")
        );
        assert_eq!(
            normalized_simple_command_name(&argv(&["builtin", "--", "cd", "/tmp"])),
            Some("cd")
        );
        let commands = [argv(&["cd", "/repo"]), argv(&["git", "status"])];
        let refs: Vec<&[String]> = commands.iter().map(Vec::as_slice).collect();
        assert!(analysis_contains_git_and_directory_change(&refs));
    }

    #[test]
    fn untrusted_gitdir_inside_workspace_is_unsafe() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let work = root.join("work");
        let inner = work.join("inner.git");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("a.txt"), "hello").unwrap();

        // A .git file pointing at metadata inside the agent-writable workspace is unsafe.
        fs::write(work.join(".git"), format!("gitdir: {}\n", inner.display())).unwrap();
        assert!(is_git_runtime_context_unsafe(Some(work.to_str().unwrap())));

        // Complete checkout metadata in .git is trusted.
        fs::remove_file(work.join(".git")).unwrap();
        fs::create_dir_all(work.join(".git/objects")).unwrap();
        fs::create_dir_all(work.join(".git/refs")).unwrap();
        fs::write(work.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(!is_git_runtime_context_unsafe(Some(work.to_str().unwrap())));

        // Bare-like indicators at the cwd (HEAD/objects/refs, no .git) are unsafe.
        let bare = root.join("bare-like");
        fs::create_dir_all(bare.join("objects")).unwrap();
        fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(is_git_runtime_context_unsafe(Some(bare.to_str().unwrap())));

        // A .git file pointing outside the workspace at a valid git dir is trusted.
        let outside = root.join("outside").join("repo").join(".git");
        fs::create_dir_all(outside.join("objects")).unwrap();
        fs::create_dir_all(outside.join("refs")).unwrap();
        fs::write(outside.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let redirected = root.join("redirected");
        fs::create_dir_all(&redirected).unwrap();
        fs::write(
            redirected.join(".git"),
            format!("gitdir: {}\n", outside.display()),
        )
        .unwrap();
        assert!(!is_git_runtime_context_unsafe(Some(
            redirected.to_str().unwrap()
        )));
    }
}
