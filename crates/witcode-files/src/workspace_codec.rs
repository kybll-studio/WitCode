//! Columnar workspace file entry codec (mirrors upstream `workspaceFileEntriesCodec.ts`).
//!
//! Each line is `type\trelativePath`; `name` and `path` are reconstructed on
//! unpack so large workspaces do not duplicate them on the wire.

/// One workspace file entry as encoded by `listWorkspaceFilesRange`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFileEntry {
    pub name: String,
    pub path: String,
    pub relative_path: String,
    pub is_directory: bool,
}

impl WorkspaceFileEntry {
    pub fn type_str(&self) -> &'static str {
        if self.is_directory {
            "directory"
        } else {
            "file"
        }
    }
}

fn escape_field(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Mirrors `value.replace(/\\(.)/g, ...)` in upstream `unescapeField`.
fn unescape_field(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            result.push(ch);
            continue;
        }
        match chars.peek().copied() {
            None => result.push('\\'),
            // JavaScript's `.` in `/\\(.)/g` does not match a newline; a
            // trailing backslash before a newline stays literal.
            Some('\n') => result.push('\\'),
            Some(next) => {
                chars.next();
                match next {
                    't' => result.push('\t'),
                    'n' => result.push('\n'),
                    other => result.push(other),
                }
            }
        }
    }
    result
}

/// Packs entries into the columnar `type\trelativePath` representation.
pub fn pack_workspace_file_entries(entries: &[WorkspaceFileEntry]) -> String {
    let mut packed = String::new();
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            packed.push('\n');
        }
        packed.push_str(entry.type_str());
        packed.push('\t');
        packed.push_str(&escape_field(&entry.relative_path));
    }
    packed
}

/// Unpacks a packed chunk and rebuilds `name`/`path` relative to `root_path`.
///
/// Matches upstream's separator heuristic: a root containing `\` produces
/// Windows-style paths; otherwise `/` is used.
pub fn unpack_workspace_file_entries(packed: &str, root_path: &str) -> Vec<WorkspaceFileEntry> {
    if packed.is_empty() {
        return Vec::new();
    }
    let separator = if root_path.contains('\\') { '\\' } else { '/' };
    let prefix = if root_path.ends_with('/') || root_path.ends_with('\\') {
        root_path.to_owned()
    } else {
        format!("{root_path}{separator}")
    };
    let mut entries = Vec::new();
    for line in packed.split('\n') {
        if line.is_empty() {
            continue;
        }
        let Some(tab_at) = line.find('\t') else {
            continue;
        };
        let relative_path = unescape_field(&line[tab_at + 1..]);
        let name = relative_path
            .rsplit_once('/')
            .map(|(_, name)| name.to_owned())
            .unwrap_or_else(|| relative_path.clone());
        let path_part = if separator == '/' {
            relative_path.clone()
        } else {
            relative_path.replace('/', "\\")
        };
        entries.push(WorkspaceFileEntry {
            name,
            path: format!("{prefix}{path_part}"),
            relative_path,
            is_directory: &line[..tab_at] == "directory",
        });
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_and_unpack_roundtrip_with_escapes() {
        let entries = vec![
            WorkspaceFileEntry {
                name: "src".to_owned(),
                path: "/root/src".to_owned(),
                relative_path: "src".to_owned(),
                is_directory: true,
            },
            WorkspaceFileEntry {
                name: "a\tb\\c\nd".to_owned(),
                path: "/root/src/a\tb\\c\nd".to_owned(),
                relative_path: "src/a\tb\\c\nd".to_owned(),
                is_directory: false,
            },
        ];
        let packed = pack_workspace_file_entries(&entries);
        assert_eq!(packed, "directory\tsrc\nfile\tsrc/a\\tb\\\\c\\nd");
        assert_eq!(unpack_workspace_file_entries(&packed, "/root"), entries);
    }

    #[test]
    fn unpack_matches_js_edge_cases() {
        assert!(unpack_workspace_file_entries("", "/root").is_empty());
        assert!(unpack_workspace_file_entries("badline", "/root").is_empty());
        let unpacked = unpack_workspace_file_entries("file\ta\\nb/c.txt", r"C:\work");
        assert_eq!(unpacked.len(), 1);
        assert_eq!(unpacked[0].relative_path, "a\nb/c.txt");
        assert_eq!(unpacked[0].name, "c.txt");
        assert_eq!(unpacked[0].path, "C:\\work\\a\nb\\c.txt");
        let root_trailing = unpack_workspace_file_entries("file\tdir/f.txt", "/root/");
        assert_eq!(root_trailing[0].path, "/root/dir/f.txt");
    }
}
