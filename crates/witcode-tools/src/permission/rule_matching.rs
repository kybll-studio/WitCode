//! Port of `core/src/permission/rule-matching.ts` and URL helpers.

use regex::Regex;

/// Convert a permission wildcard (`*`) pattern into an anchored regular expression.
/// Every regex metacharacter except `*` is escaped literally.
pub fn wildcard_to_regex_pattern(pattern: &str) -> String {
    let mut escaped = String::with_capacity(pattern.len() + 4);
    escaped.push('^');
    for ch in pattern.chars() {
        if ch == '*' {
            escaped.push_str(".*");
        } else {
            escaped.push_str(&regex::escape(&ch.to_string()));
        }
    }
    escaped.push('$');
    escaped
}

pub fn wildcard_matches(pattern: &str, subject: &str) -> bool {
    match Regex::new(&wildcard_to_regex_pattern(pattern)) {
        Ok(regex) => regex.is_match(subject),
        Err(_) => false,
    }
}

fn wildcard_to_regex(pattern: &str) -> Option<Regex> {
    Regex::new(&wildcard_to_regex_pattern(pattern)).ok()
}

/// Parse the host part of an absolute URL, emulating WHATWG `new URL(value).hostname`.
pub fn url_hostname(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let scheme_end = trimmed.find("://")?;
    let scheme = &trimmed[..scheme_end];
    if scheme.is_empty()
        || !scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let rest = &trimmed[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let mut authority = &rest[..authority_end];
    if let Some(at) = authority.rfind('@') {
        authority = &authority[at + 1..];
    }
    if authority.is_empty() {
        return None;
    }
    let host = if authority.starts_with('[') {
        let end = authority.find(']')?;
        // Node's URL.hostname keeps IPv6 brackets.
        &authority[..=end]
    } else if let Some(colon) = authority.rfind(':') {
        let port = &authority[colon + 1..];
        if port.is_empty() || port.chars().all(|c| c.is_ascii_digit()) {
            &authority[..colon]
        } else {
            authority
        }
    } else {
        authority
    };
    let normalized = host.to_lowercase();
    let normalized = normalized.trim_end_matches('.');
    if normalized.is_empty() {
        return None;
    }
    Some(normalized.to_string())
}

/// Parse URL into (hostname, raw pathname). Pathname has query/fragment removed.
pub fn url_host_and_path(url: &str) -> Option<(String, String)> {
    let hostname = url_hostname(url)?;
    let trimmed = url.trim();
    let scheme_end = trimmed.find("://")?;
    let rest = &trimmed[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let after_authority = &rest[authority_end..];
    let path = if !after_authority.starts_with('/') {
        "/".to_string()
    } else {
        let end = after_authority
            .find(['?', '#'])
            .unwrap_or(after_authority.len());
        after_authority[..end].to_string()
    };
    Some((hostname, path))
}

/// Upstream `domainRuleSubject`: `domain:<lowercase hostname>` (trailing dot stripped).
pub fn domain_rule_subject(url: &str) -> Option<String> {
    url_hostname(url).map(|host| format!("domain:{host}"))
}

/// Upstream `webFetchRuleSubjects`.
pub fn webfetch_rule_subjects(url: &str) -> Vec<String> {
    domain_rule_subject(url).into_iter().collect()
}

/// `matchesRuleContent`: `prefix:*` matches prefix itself or prefix followed by space/tab;
/// `*` wildcard patterns match with `wildcardToRegExp`; otherwise exact equality.
pub fn matches_rule_content(subject: &str, rule_content: &str) -> bool {
    if let Some(prefix) = rule_content.strip_suffix(":*") {
        return subject == prefix
            || subject.starts_with(&format!("{prefix} "))
            || subject.starts_with(&format!("{prefix}\t"));
    }
    if rule_content.contains('*') {
        return wildcard_to_regex(rule_content).is_some_and(|regex| regex.is_match(subject));
    }
    subject == rule_content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_escapes_regex_metacharacters() {
        assert!(wildcard_matches("src/*.ts", "src/a.ts"));
        assert!(!wildcard_matches("src/*.ts", "src/a.js"));
        assert!(wildcard_matches("a.b", "a.b"));
        assert!(!wildcard_matches("a.b", "axb"));
        assert!(wildcard_matches("*", "anything one line"));
        // Rust/JS regex `.` does not match newlines by default.
        assert!(!wildcard_matches("*", "anything\nstill one line"));
    }

    #[test]
    fn prefix_rule_content_semantics() {
        assert!(matches_rule_content("git status", "git status:*"));
        assert!(matches_rule_content("git status --short", "git status:*"));
        assert!(matches_rule_content("git status\t--short", "git status:*"));
        assert!(!matches_rule_content("git statusx", "git status:*"));
        assert!(!matches_rule_content("git", "git status:*"));
        assert!(matches_rule_content("git status", "git status:*"));
        assert!(!matches_rule_content("/other/path", "/ws/*"));
        assert!(matches_rule_content("/ws/a/b", "/ws/*"));
    }

    #[test]
    fn domain_subject_normalizes_host() {
        assert_eq!(
            domain_rule_subject("https://Example.COM./path?x=1"),
            Some("domain:example.com".to_string())
        );
        assert_eq!(
            domain_rule_subject("http://user:pass@docs.rs:8080/x"),
            Some("domain:docs.rs".to_string())
        );
        assert_eq!(domain_rule_subject("not a url"), None);
        assert_eq!(domain_rule_subject("file:///tmp/x"), None);
        assert_eq!(
            webfetch_rule_subjects("https://api.github.com/repos"),
            vec!["domain:api.github.com".to_string()]
        );
    }

    #[test]
    fn host_and_path_parse() {
        assert_eq!(
            url_host_and_path("https://example.com/docs/a?x=1#y"),
            Some(("example.com".to_string(), "/docs/a".to_string()))
        );
        assert_eq!(
            url_host_and_path("https://example.com?x=1"),
            Some(("example.com".to_string(), "/".to_string()))
        );
    }
}
