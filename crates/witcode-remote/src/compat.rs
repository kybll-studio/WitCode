//! Source Server compatibility manifest and version comparison.
//!
//! Mirrors upstream `packages/shared/src/source-server/compatibility.ts`.

use serde_json::{Map, Value as Json};

use crate::error::{ServiceError, ServiceResult};
use crate::model::{expect_object, reject_unknown_fields};

pub const SOURCE_SERVER_LIFECYCLE_CONTROL_MIN_VERSION: &str = "3.17.0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatibilityManifest {
    pub product_version: String,
    pub min_compatible_version: String,
}

impl CompatibilityManifest {
    pub fn new(
        product_version: impl Into<String>,
        min_compatible_version: impl Into<String>,
    ) -> Self {
        Self {
            product_version: product_version.into(),
            min_compatible_version: min_compatible_version.into(),
        }
    }

    pub fn to_json(&self) -> Json {
        let mut map = Map::new();
        map.insert("schemaVersion".to_owned(), Json::from(1));
        map.insert(
            "productVersion".to_owned(),
            Json::String(self.product_version.clone()),
        );
        map.insert(
            "minCompatibleVersion".to_owned(),
            Json::String(self.min_compatible_version.clone()),
        );
        Json::Object(map)
    }

    pub fn parse(value: &Json) -> ServiceResult<Self> {
        let obj = expect_object(value, "compatibilityManifest")?;
        reject_unknown_fields(
            obj,
            &["schemaVersion", "productVersion", "minCompatibleVersion"],
            "compatibilityManifest",
        )?;
        match obj.get("schemaVersion") {
            Some(Json::Number(number)) if number.as_i64() == Some(1) => {}
            _ => {
                return Err(ServiceError::new(
                    "compatibilityManifest.schemaVersion must be 1",
                ))
            }
        }
        let product_version =
            required_nonempty_string(obj, "productVersion", "compatibilityManifest")?;
        let min_compatible_version =
            required_nonempty_string(obj, "minCompatibleVersion", "compatibilityManifest")?;
        Ok(Self {
            product_version,
            min_compatible_version,
        })
    }
}

pub fn required_nonempty_string(
    obj: &Map<String, Json>,
    key: &str,
    context: &str,
) -> ServiceResult<String> {
    match obj.get(key) {
        Some(Json::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(ServiceError::new(format!(
                    "{context}.{key} must be a non-empty string"
                )))
            } else {
                Ok(trimmed.to_owned())
            }
        }
        Some(_) => Err(ServiceError::new(format!(
            "{context}.{key} must be a string"
        ))),
        None => Err(ServiceError::new(format!(
            "Missing required field: {context}.{key}"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<String>,
}

pub fn parse_version(value: &str) -> Result<ParsedVersion, String> {
    let trimmed = value.trim();
    let without_v = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let without_build = without_v.split('+').next().unwrap_or(without_v);
    let (core, prerelease) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return Err(format!("Invalid compatibility version: {value}"));
    }
    let parse_part = |part: &str| -> Result<u64, String> {
        if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(format!("Invalid compatibility version: {value}"));
        }
        part.parse::<u64>()
            .map_err(|_| format!("Invalid compatibility version: {value}"))
    };
    let major = parse_part(parts[0])?;
    let minor = parse_part(parts[1])?;
    let patch = parse_part(parts[2])?;
    if let Some(pre) = prerelease {
        if pre.is_empty()
            || pre.split('.').any(|id| {
                id.is_empty() || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
            })
        {
            return Err(format!("Invalid compatibility version: {value}"));
        }
    }
    Ok(ParsedVersion {
        major,
        minor,
        patch,
        prerelease: prerelease
            .map(|pre| pre.split('.').map(ToOwned::to_owned).collect())
            .unwrap_or_default(),
    })
}

fn compare_identifier(left: &str, right: &str) -> std::cmp::Ordering {
    let left_numeric = !left.is_empty() && left.chars().all(|ch| ch.is_ascii_digit());
    let right_numeric = !right.is_empty() && right.chars().all(|ch| ch.is_ascii_digit());
    match (left_numeric, right_numeric) {
        (true, true) => left
            .parse::<u64>()
            .unwrap_or(0)
            .cmp(&right.parse::<u64>().unwrap_or(0)),
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => left.cmp(right),
    }
}

pub fn compare_compatibility_versions(
    left: &str,
    right: &str,
) -> Result<std::cmp::Ordering, String> {
    let a = parse_version(left)?;
    let b = parse_version(right)?;
    for (l, r) in [(a.major, b.major), (a.minor, b.minor), (a.patch, b.patch)] {
        if l != r {
            return Ok(l.cmp(&r));
        }
    }
    if a.prerelease.is_empty() || b.prerelease.is_empty() {
        return Ok(match (a.prerelease.is_empty(), b.prerelease.is_empty()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => std::cmp::Ordering::Equal,
        });
    }
    let length = a.prerelease.len().max(b.prerelease.len());
    for index in 0..length {
        match (a.prerelease.get(index), b.prerelease.get(index)) {
            (Some(l), Some(r)) => {
                let ordering = compare_identifier(l, r);
                if ordering != std::cmp::Ordering::Equal {
                    return Ok(ordering);
                }
            }
            (None, Some(_)) => return Ok(std::cmp::Ordering::Less),
            (Some(_), None) => return Ok(std::cmp::Ordering::Greater),
            (None, None) => break,
        }
    }
    Ok(std::cmp::Ordering::Equal)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceServerCompatibilityResult {
    pub compatible: bool,
    pub update_available: bool,
    pub newer_endpoint: String,
    pub upgrade_target: Option<String>,
    pub newer_version: String,
    pub older_version: String,
    pub required_minimum_version: String,
}

pub fn evaluate_source_server_compatibility(
    controller: &CompatibilityManifest,
    server: &CompatibilityManifest,
) -> SourceServerCompatibilityResult {
    let comparison =
        compare_compatibility_versions(&controller.product_version, &server.product_version)
            .unwrap_or(std::cmp::Ordering::Equal);
    let newer_endpoint = match comparison {
        std::cmp::Ordering::Greater => "controller",
        std::cmp::Ordering::Less => "server",
        std::cmp::Ordering::Equal => "equal",
    };
    let (newer, older) = if comparison == std::cmp::Ordering::Less {
        (server, controller)
    } else {
        (controller, server)
    };
    let compatible =
        compare_compatibility_versions(&older.product_version, &newer.min_compatible_version)
            .map(|ordering| ordering != std::cmp::Ordering::Less)
            .unwrap_or(false);
    let upgrade_target = if compatible {
        None
    } else if comparison == std::cmp::Ordering::Less {
        Some("controller".to_owned())
    } else {
        Some("server".to_owned())
    };
    SourceServerCompatibilityResult {
        compatible,
        update_available: comparison != std::cmp::Ordering::Equal,
        newer_endpoint: newer_endpoint.to_owned(),
        upgrade_target,
        newer_version: newer.product_version.clone(),
        older_version: older.product_version.clone(),
        required_minimum_version: newer.min_compatible_version.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_like_upstream() {
        assert_eq!(
            compare_compatibility_versions("4.2.0", "4.1.9").unwrap(),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_compatibility_versions("4.2.0-rc.1", "4.2.0").unwrap(),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_compatibility_versions("4.2.0", "4.2.0").unwrap(),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn evaluates_compatibility() {
        let controller = CompatibilityManifest::new("4.2.0", "4.2.0");
        let older = CompatibilityManifest::new("4.1.0", "4.1.0");
        let result = evaluate_source_server_compatibility(&controller, &older);
        assert!(!result.compatible);
        assert_eq!(result.upgrade_target.as_deref(), Some("server"));
    }
}
