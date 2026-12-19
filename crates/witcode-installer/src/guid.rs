//! MSI ProductCode (GUID) parsing and normalization.
//!
//! ARP values produced by `msiexec` look like `msiexec.exe /x {GUID}` or
//! `msiexec.exe /x {GUID} /qn`, sometimes quoted and with mixed case. The
//! installer stores the canonical braced upper-case form in
//! `WitCodeMsiProductCode`, and the uninstaller passes it back to msiexec.

/// Normalizes a single GUID into canonical `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`
/// form (upper-case, braces). Returns `None` when the value is not a GUID.
pub fn normalize_product_code(input: &str) -> Option<String> {
    let mut s = input.trim();
    // Strip surrounding single or double quotes, if present.
    loop {
        let bytes = s.as_bytes();
        if bytes.len() >= 2
            && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
                || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
        {
            s = s[1..s.len() - 1].trim();
        } else {
            break;
        }
    }
    let inner = if let Some(stripped) = s.strip_prefix('{') {
        stripped.strip_suffix('}')?
    } else {
        s
    };
    if inner.len() != 36 {
        return None;
    }
    let bytes = inner.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        let is_dash_pos = matches!(idx, 8 | 13 | 18 | 23);
        if is_dash_pos {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(format!("{{{}}}", inner.to_ascii_uppercase()))
}

/// Finds the first valid braced GUID in an arbitrary command line.
fn find_braced_guid(command: &str) -> Option<String> {
    let bytes = command.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some(rel_end) = command[i + 1..].find('}') {
                let end = i + 1 + rel_end;
                let candidate = &command[i..=end];
                if let Some(code) = normalize_product_code(candidate) {
                    return Some(code);
                }
            }
        }
        i += 1;
    }
    None
}

/// Extracts an MSI ProductCode from an uninstall command line.
///
/// Supports `msiexec.exe /x {GUID}`, `msiexec.exe /x {GUID} /qn`, quoted
/// executables, quoted GUIDs, mixed case and `/uninstall`, plus an unbraced
/// GUID directly after `/x`.
pub fn find_product_code_in_command(command: &str) -> Option<String> {
    if let Some(code) = find_braced_guid(command) {
        return Some(code);
    }

    // Fallback: an unbraced GUID token following /x or /uninstall.
    let tokens: Vec<String> = command
        .split_whitespace()
        .map(|t| {
            t.trim_matches(|c| c == '"' || c == '\'')
                .trim_end_matches(',')
                .to_string()
        })
        .collect();
    for pair in tokens.windows(2) {
        let flag = pair[0].trim_matches(|c| c == '"' || c == '\'');
        if flag.eq_ignore_ascii_case("/x") || flag.eq_ignore_ascii_case("/uninstall") {
            if let Some(code) = normalize_product_code(&pair[1]) {
                return Some(code);
            }
        }
    }
    None
}

/// Resolves the installed product code using the stored hidden value first,
/// then falling back to `UninstallString` and `QuietUninstallString`.
pub fn resolve_product_code(
    stored: Option<&str>,
    uninstall_string: Option<&str>,
    quiet_uninstall_string: Option<&str>,
) -> Option<String> {
    stored
        .and_then(normalize_product_code)
        .or_else(|| uninstall_string.and_then(find_product_code_in_command))
        .or_else(|| quiet_uninstall_string.and_then(find_product_code_in_command))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUID: &str = "{176DA09D-79F0-4241-BD7A-DDEEC69E59E9}";

    #[test]
    fn normalizes_braced_and_unbraced_forms() {
        assert_eq!(
            normalize_product_code("  {176da09d-79f0-4241-bd7a-ddeec69e59e9} "),
            Some(GUID.to_string())
        );
        assert_eq!(
            normalize_product_code("\"176DA09D-79F0-4241-BD7A-DDEEC69E59E9\""),
            Some(GUID.to_string())
        );
        assert_eq!(normalize_product_code("{not-a-guid}"), None);
        assert_eq!(normalize_product_code(""), None);
        assert_eq!(
            normalize_product_code("176DA09D-79F0-4241-BD7A-DDEEC69E59E"),
            None
        );
        assert_eq!(
            normalize_product_code("176DA09D-79F0-4241-BD7A-DDEEC69E59E99"),
            None
        );
    }

    #[test]
    fn extracts_from_msiexec_commands() {
        assert_eq!(
            find_product_code_in_command(&format!("msiexec.exe /x {GUID}")),
            Some(GUID.to_string())
        );
        assert_eq!(
            find_product_code_in_command(&format!("msiexec.exe /x {GUID} /qn")),
            Some(GUID.to_string())
        );
        assert_eq!(
            find_product_code_in_command(
                "\"msiexec.exe\" /X \"{176da09d-79f0-4241-bd7a-ddeec69e59e9}\" /qn"
            ),
            Some(GUID.to_string())
        );
        assert_eq!(
            find_product_code_in_command(
                "msiexec.exe /uninstall 176da09d-79f0-4241-bd7a-ddeec69e59e9 /qn"
            ),
            Some(GUID.to_string())
        );
    }

    #[test]
    fn rejects_commands_without_guid() {
        assert_eq!(find_product_code_in_command("msiexec.exe /x /qn"), None);
        assert_eq!(find_product_code_in_command("uninstall.exe"), None);
        assert_eq!(
            find_product_code_in_command("msiexec.exe /x {123} /qn"),
            None
        );
        assert_eq!(find_product_code_in_command(""), None);
    }

    #[test]
    fn resolution_prefers_stored_value_then_fallbacks() {
        let other = "{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}";
        assert_eq!(
            resolve_product_code(
                Some(GUID),
                Some(&format!("msiexec.exe /x {other}")),
                Some(&format!("msiexec.exe /x {other} /qn"))
            ),
            Some(GUID.to_string())
        );
        assert_eq!(
            resolve_product_code(
                Some("garbage"),
                Some(&format!("msiexec.exe /x {other}")),
                Some(&format!("msiexec.exe /x {GUID} /qn"))
            ),
            Some(other.to_string())
        );
        assert_eq!(
            resolve_product_code(None, None, Some(&format!("msiexec.exe /x {GUID} /qn"))),
            Some(GUID.to_string())
        );
        assert_eq!(resolve_product_code(None, None, None), None);
    }
}
