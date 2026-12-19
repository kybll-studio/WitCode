//! Version comparison used by the upgrade / downgrade decision.
//!
//! Velopack versions are usually `major.minor.patch` or `major.minor.patch.build`.
//! We accept a leading `v`, ignore build metadata (`+...`) and treat prerelease
//! suffixes (`-beta.1`) as lower than the corresponding release, following
//! SemVer precedence rules closely enough for installer decisions.

use std::cmp::Ordering;

/// Parsed version with numeric components and an optional prerelease suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVersion {
    components: Vec<u64>,
    prerelease: Option<String>,
}

impl ParsedVersion {
    /// Parses `1.2.3`, `v1.2.3.4`, `1.2.3-beta.1+build5`, etc.
    pub fn parse(input: &str) -> Option<Self> {
        let trimmed = input.trim();
        let trimmed = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        if trimmed.is_empty() {
            return None;
        }
        // Build metadata does not participate in precedence.
        let without_build = trimmed.split('+').next().unwrap_or("");
        let (core, prerelease) = match without_build.split_once('-') {
            Some((core, pre)) => {
                if pre.is_empty() {
                    return None;
                }
                (core, Some(pre.to_string()))
            }
            None => (without_build, None),
        };
        if core.is_empty() {
            return None;
        }
        let mut components = Vec::new();
        for part in core.split('.') {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            components.push(part.parse::<u64>().ok()?);
        }
        Some(Self {
            components,
            prerelease,
        })
    }
}

/// Compares two version strings. Returns `None` when either side is unparsable.
pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    let pa = ParsedVersion::parse(a)?;
    let pb = ParsedVersion::parse(b)?;
    Some(compare_parsed(&pa, &pb))
}

fn compare_parsed(a: &ParsedVersion, b: &ParsedVersion) -> Ordering {
    let len = a.components.len().max(b.components.len());
    for i in 0..len {
        let av = a.components.get(i).copied().unwrap_or(0);
        let bv = b.components.get(i).copied().unwrap_or(0);
        match av.cmp(&bv) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    match (&a.prerelease, &b.prerelease) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => compare_prerelease(x, y),
    }
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(xn), Ok(yn)) => xn.cmp(&yn),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// True when `candidate` is strictly newer than `installed`.
pub fn is_newer(candidate: &str, installed: &str) -> bool {
    compare_versions(candidate, installed) == Some(Ordering::Greater)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_ordering() {
        assert_eq!(compare_versions("1.0.0", "1.0.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("1.0", "1.0.0.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("1.0.1", "1.0.0"), Some(Ordering::Greater));
        assert_eq!(compare_versions("1.0.0", "1.0.1"), Some(Ordering::Less));
        assert_eq!(compare_versions("1.10.0", "1.9.9"), Some(Ordering::Greater));
        assert_eq!(
            compare_versions("2.0.0.0", "1.99.99"),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn prefixes_metadata_and_prerelease() {
        assert_eq!(compare_versions(" v1.2.3 ", "1.2.3"), Some(Ordering::Equal));
        assert_eq!(
            compare_versions("1.2.3+abc", "1.2.3+xyz"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("1.2.3-beta.1", "1.2.3"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.2.3", "1.2.3-rc.1"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("1.2.3-beta.2", "1.2.3-beta.10"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.2.3-alpha", "1.2.3-beta"),
            Some(Ordering::Less)
        );
    }

    #[test]
    fn invalid_versions_are_rejected() {
        assert_eq!(compare_versions("", "1.0.0"), None);
        assert_eq!(compare_versions("abc", "1.0.0"), None);
        assert_eq!(compare_versions("1..0", "1.0.0"), None);
        assert_eq!(compare_versions("1.0.0-", "1.0.0"), None);
        assert_eq!(compare_versions("1.0.0", "1.0.x"), None);
        assert!(!is_newer("bad", "1.0.0"));
    }

    #[test]
    fn newer_helper() {
        assert!(is_newer("1.0.1", "1.0.0"));
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("0.9.9", "1.0.0"));
    }
}
