//! Static ACL regression tests for the Web remote control renderer response command
//! (`witcode_platform_respond`).
//!
//! These tests read the real repository sources / generated Tauri permission files so that
//! a missing AppManifest entry, missing capability grant, or over-broad grant fails loudly
//! before it reaches a desktop build.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const COMMAND: &str = "witcode_platform_respond";
const ALLOW_PERMISSION: &str = "allow-witcode-platform-respond";

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_crate_file(relative: &str) -> String {
    let path = crate_root().join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

/// Extracts the `AppManifest::new().commands(&[...])` block from `build.rs` and returns the
/// quoted command names in declaration order. Fails if the block cannot be located.
fn manifest_commands() -> Vec<String> {
    let source = read_crate_file("build.rs");
    let marker = ".commands(&[";
    let start = source
        .find(marker)
        .unwrap_or_else(|| panic!("build.rs must contain `{marker}`"))
        + marker.len();
    let rest = &source[start..];
    let end = rest
        .find("])")
        .unwrap_or_else(|| panic!("build.rs commands block is not terminated with `])`"));
    let block = &rest[..end];

    let mut commands = Vec::new();
    let mut chars = block.chars();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            let mut literal = String::new();
            for next in chars.by_ref() {
                if next == '"' {
                    break;
                }
                literal.push(next);
            }
            commands.push(literal);
        }
    }
    assert!(
        !commands.is_empty(),
        "build.rs AppManifest commands list must not be empty"
    );
    commands
}

/// Extracts the `tauri::generate_handler![...]` block from `lib.rs`.
fn generate_handler_block() -> String {
    let source = read_crate_file("src/lib.rs");
    let marker = "generate_handler![";
    let start = source
        .find(marker)
        .unwrap_or_else(|| panic!("src/lib.rs must contain `{marker}`"))
        + marker.len();
    let rest = &source[start..];
    let end = rest
        .find("])")
        .unwrap_or_else(|| panic!("generate_handler! block is not terminated with `])`"));
    rest[..end].to_owned()
}

/// Finds the JSON array value that follows `"key":` and returns its quoted string elements.
/// The capability files are plain flat objects; this tiny scanner avoids extra test
/// dependencies while still validating the real JSON structure and string boundaries.
fn json_string_array(source: &str, key: &str) -> Vec<String> {
    let key_marker = format!("\"{key}\"");
    let key_start = source
        .find(&key_marker)
        .unwrap_or_else(|| panic!("capability JSON must contain key `{key}`"));
    let after_key = &source[key_start + key_marker.len()..];
    let colon = after_key
        .find(':')
        .unwrap_or_else(|| panic!("capability JSON key `{key}` must be followed by `:`"));
    let after_colon = after_key[colon + 1..].trim_start();
    assert!(
        after_colon.starts_with('['),
        "capability JSON key `{key}` must hold an array"
    );
    let body = &after_colon[1..];
    let mut values = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut current = String::new();
    let mut closed = false;
    for ch in body.chars() {
        if in_string {
            if escaped {
                current.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                values.push(std::mem::take(&mut current));
                in_string = false;
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == ']' {
            closed = true;
            break;
        } else if ch == '{' || ch == '[' {
            panic!("capability JSON key `{key}` must be a flat array of strings");
        }
    }
    assert!(
        closed,
        "capability JSON array for key `{key}` is not terminated"
    );
    assert!(
        !in_string,
        "capability JSON string for key `{key}` is not terminated"
    );
    values
}

fn json_string_field(source: &str, key: &str) -> String {
    let key_marker = format!("\"{key}\"");
    let key_start = source
        .find(&key_marker)
        .unwrap_or_else(|| panic!("capability JSON must contain key `{key}`"));
    let after_key = &source[key_start + key_marker.len()..];
    let colon = after_key
        .find(':')
        .unwrap_or_else(|| panic!("capability JSON key `{key}` must be followed by `:`"));
    let after_colon = after_key[colon + 1..].trim_start();
    assert!(
        after_colon.starts_with('"'),
        "capability JSON key `{key}` must hold a string"
    );
    let mut value = String::new();
    let mut escaped = false;
    let mut closed = false;
    for ch in after_colon[1..].chars() {
        if escaped {
            value.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            closed = true;
            break;
        } else {
            value.push(ch);
        }
    }
    assert!(
        closed,
        "capability JSON string for key `{key}` is not terminated"
    );
    value
}

fn capability_permissions(file_name: &str) -> BTreeSet<String> {
    let source = read_crate_file(&format!("capabilities/{file_name}"));
    let permissions = json_string_array(&source, "permissions");
    assert!(
        !permissions.is_empty(),
        "capabilities/{file_name} must declare at least one permission"
    );
    permissions.into_iter().collect()
}

fn capability_files() -> Vec<String> {
    let dir = crate_root().join("capabilities");
    let mut files: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("failed to list {}: {error}", dir.display()))
        .map(|entry| entry.expect("failed to read capability entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .map(|path| {
            path.file_name()
                .expect("capability path has a file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    files.sort();
    assert!(
        files.iter().any(|name| name == "default.json"),
        "capabilities/default.json must exist, found {files:?}"
    );
    files
}

#[test]
fn build_manifest_registers_platform_respond() {
    let commands = manifest_commands();
    let occurrences = commands.iter().filter(|cmd| *cmd == COMMAND).count();
    assert_eq!(
        occurrences, 1,
        "`{COMMAND}` must appear exactly once in build.rs AppManifest commands, found {commands:?}"
    );
}

#[test]
fn default_capability_allows_platform_respond_for_main_window_only() {
    let source = read_crate_file("capabilities/default.json");
    assert_eq!(
        json_string_field(&source, "identifier"),
        "default",
        "capabilities/default.json must declare the `default` capability"
    );
    let windows = json_string_array(&source, "windows");
    assert_eq!(
        windows,
        vec!["main".to_owned()],
        "default capability must target only the `main` window"
    );

    let permissions = capability_permissions("default.json");
    assert!(
        permissions.contains(ALLOW_PERMISSION),
        "capabilities/default.json must grant `{ALLOW_PERMISSION}`"
    );
    assert!(
        !permissions
            .iter()
            .any(|permission| permission.contains('*') || permission == "default"),
        "capabilities/default.json must not grant wildcard/app-default permissions: {permissions:?}"
    );
}

#[test]
fn no_other_capability_grants_platform_respond() {
    let files = capability_files();
    for file in files {
        if file == "default.json" {
            continue;
        }
        let permissions = capability_permissions(&file);
        assert!(
            !permissions.contains(ALLOW_PERMISSION),
            "capabilities/{file} must not grant `{ALLOW_PERMISSION}`"
        );
        assert!(
            !permissions
                .iter()
                .any(|permission| permission.contains('*')),
            "capabilities/{file} must not grant wildcard permissions: {permissions:?}"
        );
    }

    let update_status = capability_permissions("update-status.json");
    assert!(
        !update_status.contains(ALLOW_PERMISSION),
        "update-status window capability must never grant `{ALLOW_PERMISSION}`"
    );
}

#[test]
fn invoke_handler_registers_platform_respond_command() {
    let handler = generate_handler_block();
    let entries: Vec<&str> = handler
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    let matches: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| *entry == COMMAND || entry.rsplit("::").next() == Some(COMMAND))
        .collect();
    assert_eq!(
        matches,
        vec![COMMAND],
        "generate_handler! must register `{COMMAND}` exactly once, found entries {entries:?}"
    );

    let source = read_crate_file("src/lib.rs");
    let command_attribute = "#[tauri::command]";
    let function_marker = format!("fn {COMMAND}(");
    let function_index = source
        .find(&function_marker)
        .unwrap_or_else(|| panic!("src/lib.rs must define `{function_marker}`"));
    let preceding = &source[..function_index];
    let after_attribute = preceding
        .rsplit(command_attribute)
        .next()
        .filter(|tail| preceding.len() > tail.len())
        .unwrap_or_else(|| {
            panic!("src/lib.rs `{COMMAND}` must be annotated with `{command_attribute}`")
        });
    assert!(
        !after_attribute.contains("fn "),
        "src/lib.rs `{COMMAND}` must be the next item after its `{command_attribute}` attribute"
    );
}

#[test]
fn autogenerated_permission_grants_platform_respond() {
    let path: PathBuf = crate_root()
        .join("permissions")
        .join("autogenerated")
        .join(format!("{COMMAND}.toml"));
    assert!(
        Path::new(&path).is_file(),
        "expected tauri-build generated permission file {}",
        path.display()
    );
    let source = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
    assert!(
        source.contains(&format!("identifier = \"{ALLOW_PERMISSION}\"")),
        "{} must define `{ALLOW_PERMISSION}`:\n{source}",
        path.display()
    );
    assert!(
        source.contains(&format!("commands.allow = [\"{COMMAND}\"]")),
        "{} must allow `{COMMAND}`:\n{source}",
        path.display()
    );
    assert!(
        source.contains("identifier = \"deny-witcode-platform-respond\""),
        "{} must define the matching deny permission:\n{source}",
        path.display()
    );
    assert!(
        source.contains(&format!("commands.deny = [\"{COMMAND}\"]")),
        "{} must deny `{COMMAND}` for the deny permission:\n{source}",
        path.display()
    );
    assert!(
        !source.contains('*'),
        "{} must not contain wildcard grants:\n{source}",
        path.display()
    );
}

#[test]
fn every_manifest_command_has_autogenerated_permission() {
    let autogenerated_dir = crate_root().join("permissions").join("autogenerated");
    let mut missing = Vec::new();
    for command in manifest_commands() {
        let file = autogenerated_dir.join(format!("{command}.toml"));
        if !file.is_file() {
            missing.push(command);
        }
    }
    assert!(
        missing.is_empty(),
        "build.rs AppManifest commands missing generated permissions: {missing:?}"
    );
}
