//! Canonical JSON hashing and confirm/continuation integrity checks (port of
//! upstream `conversationShareIntegrity.ts`).

use serde_json::{Number, Value as Json};

use crate::error::{ShareError, ShareResult};
use crate::types::{
    ArtifactDescriptor, ConfirmProjection, ConversationShareConfirmRequest, DisclosureConfirmation,
    ShareIntegrity,
};
use crate::util::{is_sha256_hex, sha256_hex};

/// Formats a finite JSON number the way ECMAScript `JSON.stringify` does
/// (shortest round-trip, no `.0` suffix, `1e+21` style exponents).
fn canonical_number(number: &Number) -> Result<String, String> {
    if let Some(integer) = number.as_i64() {
        return Ok(integer.to_string());
    }
    if let Some(integer) = number.as_u64() {
        return Ok(integer.to_string());
    }
    let value = number
        .as_f64()
        .ok_or_else(|| "Conversation share JSON numbers must be finite".to_owned())?;
    if !value.is_finite() {
        return Err("Conversation share JSON numbers must be finite".to_owned());
    }
    if value == 0.0 {
        return Ok("0".to_owned());
    }
    let negative = value.is_sign_negative();
    let absolute = value.abs();
    let scientific = format!("{absolute:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .ok_or_else(|| "unable to format number".to_owned())?;
    let exponent: i32 = exponent
        .parse()
        .map_err(|_| "unable to format number exponent".to_owned())?;
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let k = digits.len() as i32;
    let n = exponent + 1;
    let mut output = if k <= n && n <= 21 {
        let mut text = digits.to_owned();
        text.push_str(&"0".repeat((n - k) as usize));
        text
    } else if 0 < n && n <= 21 {
        let split = n as usize;
        format!("{}.{}", &digits[..split], &digits[split..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{}", "0".repeat((-n) as usize), digits)
    } else {
        let exponent_part = n - 1;
        let sign = if exponent_part >= 0 { "+" } else { "" };
        if digits.len() == 1 {
            format!("{digits}e{sign}{exponent_part}")
        } else {
            format!("{}.{}e{sign}{exponent_part}", &digits[..1], &digits[1..])
        }
    };
    if negative {
        output.insert(0, '-');
    }
    Ok(output)
}

fn canonicalize_value(value: &Json, output: &mut String) -> Result<(), String> {
    match value {
        Json::Null => output.push_str("null"),
        Json::Bool(true) => output.push_str("true"),
        Json::Bool(false) => output.push_str("false"),
        Json::Number(number) => output.push_str(&canonical_number(number)?),
        Json::String(text) => {
            let quoted = serde_json::to_string(text).map_err(|error| {
                format!("Conversation share JSON string cannot be encoded: {error}")
            })?;
            output.push_str(&quoted);
        }
        Json::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                canonicalize_value(item, output)?;
            }
            output.push(']');
        }
        Json::Object(entries) => {
            let mut keys: Vec<&String> = entries.keys().collect();
            keys.sort();
            output.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                let quoted_key = serde_json::to_string(key).map_err(|error| {
                    format!("Conversation share JSON key cannot be encoded: {error}")
                })?;
                output.push_str(&quoted_key);
                output.push(':');
                let entry = entries
                    .get(key)
                    .ok_or_else(|| "missing object entry".to_owned())?;
                canonicalize_value(entry, output)?;
            }
            output.push('}');
        }
    }
    Ok(())
}

/// Canonical JSON string (object keys sorted recursively, JS number format).
pub fn canonicalize_conversation_share_json(value: &Json) -> Result<String, String> {
    let mut output = String::new();
    canonicalize_value(value, &mut output)?;
    Ok(output)
}

/// SHA-256 over the canonical JSON representation (lowercase hex).
pub fn sha256_conversation_share_json(value: &Json) -> Result<String, String> {
    let canonical = canonicalize_conversation_share_json(value)?;
    Ok(sha256_hex(canonical.as_bytes()))
}

/// Builds the confirm request and its integrity digests.
///
/// Artifacts are sorted by `artifact_id`; the confirm payload deliberately does
/// not embed the artifact descriptors (the server reconstructs them from the
/// preparation/upload state and only commits the digests).
pub fn build_conversation_share_confirm_request(
    selected_product_turn_ids: Vec<String>,
    projection: ConfirmProjection,
    artifacts: &[ArtifactDescriptor],
    disclosure_confirmation: DisclosureConfirmation,
) -> ShareResult<ConversationShareConfirmRequest> {
    if selected_product_turn_ids.is_empty() {
        return Err(ShareError::new(
            "invalid_contract",
            "Conversation share confirm request is missing selected product turns",
        ));
    }
    if disclosure_confirmation.version != 1
        || disclosure_confirmation.accepted_at < 0
        || !disclosure_confirmation.acknowledged_no_secret_detection
    {
        return Err(ShareError::new(
            "disclosure_required",
            "Explicit disclosure confirmation is required",
        ));
    }
    let mut sorted_artifacts: Vec<&ArtifactDescriptor> = artifacts.iter().collect();
    sorted_artifacts.sort_by(|left, right| left.artifact_id.cmp(&right.artifact_id));
    for artifact in &sorted_artifacts {
        artifact
            .validate()
            .map_err(|message| ShareError::new("invalid_contract", message))?;
    }
    let projection_sha256 = sha256_conversation_share_json(&Json::Array(projection.rows.clone()))
        .map_err(|message| ShareError::new("invalid_contract", message))?;
    let artifact_json = serde_json::to_value(
        sorted_artifacts
            .iter()
            .map(|artifact| (*artifact).clone())
            .collect::<Vec<_>>(),
    )
    .map_err(|error| ShareError::new("invalid_contract", error.to_string()))?;
    let artifact_set_sha256 = sha256_conversation_share_json(&artifact_json)
        .map_err(|message| ShareError::new("invalid_contract", message))?;
    let content_blocks_sha256 = match &projection.content_blocks {
        Some(blocks) => Some(
            sha256_conversation_share_json(&Json::Array(blocks.clone()))
                .map_err(|message| ShareError::new("invalid_contract", message))?,
        ),
        None => None,
    };
    Ok(ConversationShareConfirmRequest {
        selected_product_turn_ids,
        projection,
        integrity: ShareIntegrity {
            content_blocks_sha256,
            projection_sha256,
            artifact_set_sha256,
        },
        disclosure_confirmation,
    })
}

fn artifact_id_of(value: &Json) -> &str {
    value
        .as_object()
        .and_then(|object| object.get("artifact_id"))
        .and_then(Json::as_str)
        .unwrap_or("")
}

fn strip_artifact_urls(value: &Json) -> Json {
    let Some(object) = value.as_object() else {
        return value.clone();
    };
    let mut stripped = object.clone();
    for key in [
        "download_url",
        "download_url_expires_at",
        "url",
        "url_expires_at",
    ] {
        stripped.remove(key);
    }
    Json::Object(stripped)
}

/// Verifies the server-provided integrity digests against the **raw** rows and
/// artifacts emitted on the wire (unknown fields are preserved on purpose so
/// additive server evolution does not break the hash).
pub fn verify_conversation_share_integrity(
    raw_rows: &Json,
    raw_content_blocks: Option<&Json>,
    raw_artifacts: &Json,
    integrity: &ShareIntegrity,
) -> Result<bool, String> {
    if !is_sha256_hex(&integrity.projection_sha256)
        || !is_sha256_hex(&integrity.artifact_set_sha256)
    {
        return Ok(false);
    }
    let content_blocks_ok = match raw_content_blocks {
        None => integrity.content_blocks_sha256.is_none(),
        Some(blocks) => {
            integrity.content_blocks_sha256.as_deref()
                == Some(
                    sha256_conversation_share_json(blocks)
                        .map_err(|error| format!("integrity hash failed: {error}"))?
                        .as_str(),
                )
        }
    };
    if !content_blocks_ok {
        return Ok(false);
    }
    let rows_hash = sha256_conversation_share_json(raw_rows)
        .map_err(|error| format!("integrity hash failed: {error}"))?;
    if rows_hash != integrity.projection_sha256 {
        return Ok(false);
    }
    let normalized_artifacts = match raw_artifacts {
        Json::Array(items) => {
            let mut sorted: Vec<Json> = items.iter().map(strip_artifact_urls).collect();
            sorted.sort_by(|left, right| artifact_id_of(left).cmp(artifact_id_of(right)));
            Json::Array(sorted)
        }
        other => other.clone(),
    };
    let artifacts_hash = sha256_conversation_share_json(&normalized_artifacts)
        .map_err(|error| format!("integrity hash failed: {error}"))?;
    Ok(artifacts_hash == integrity.artifact_set_sha256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_numbers_match_ecmascript() {
        let cases = [
            (json!(0), "0"),
            (json!(-0.0), "0"),
            (json!(1.0), "1"),
            (json!(150.0), "150"),
            (json!(1.5), "1.5"),
            (json!(0.000001), "0.000001"),
            (json!(0.0000001), "1e-7"),
            (json!(1e21), "1e+21"),
            (json!(1e20), "100000000000000000000"),
            (json!(-2.5), "-2.5"),
            (json!(123456789), "123456789"),
        ];
        for (value, expected) in cases {
            assert_eq!(
                canonicalize_conversation_share_json(&value).unwrap(),
                expected,
                "value {value}"
            );
        }
    }

    #[test]
    fn canonical_sorts_object_keys_recursively() {
        let value = json!({"b": 1, "a": {"z": [3, {"y": true, "x": null}], "k": "v\"q"}});
        assert_eq!(
            canonicalize_conversation_share_json(&value).unwrap(),
            r#"{"a":{"k":"v\"q","z":[3,{"x":null,"y":true}]},"b":1}"#
        );
    }

    fn sample_descriptor(id: &str) -> ArtifactDescriptor {
        ArtifactDescriptor {
            artifact_id: id.to_owned(),
            logical_artifact_key: format!("key-{id}"),
            producer_product_turn_id: "share-product-turn-1".to_owned(),
            artifact_version: 1,
            state: "current".to_owned(),
            reference: format!("witcode-artifact://share/{id}"),
            artifact_type: "md".to_owned(),
            display_name: "notes.md".to_owned(),
            original_path: None,
            extension: "md".to_owned(),
            mime_type: "text/markdown".to_owned(),
            size_bytes: 3,
            sha256: "a".repeat(64),
        }
    }

    #[test]
    fn confirm_request_builds_sorted_integrity_and_verifies() {
        let artifacts = vec![
            sample_descriptor("share-artifact-2"),
            sample_descriptor("share-artifact-1"),
        ];
        let request = build_conversation_share_confirm_request(
            vec!["share-product-turn-1".to_owned()],
            ConfirmProjection {
                rows: vec![json!({"rowId": 1, "kind": "turnHeader"})],
                content_blocks: None,
            },
            &artifacts,
            DisclosureConfirmation {
                version: 1,
                accepted_at: 100,
                acknowledged_no_secret_detection: true,
            },
        )
        .unwrap();
        assert_eq!(request.integrity.projection_sha256.len(), 64);
        assert_eq!(request.integrity.artifact_set_sha256.len(), 64);
        assert!(request.integrity.content_blocks_sha256.is_none());
        let request_json = serde_json::to_value(&request).unwrap();
        assert!(request_json.get("artifacts").is_none());
        let raw_artifacts = json!([
            {"artifact_id": "share-artifact-2", "url": "https://x/2", "download_url_expires_at": 1, "logical_artifact_key": "key-share-artifact-2", "producer_product_turn_id": "share-product-turn-1", "artifact_version": 1, "state": "current", "ref": "witcode-artifact://share/share-artifact-2", "artifact_type": "md", "display_name": "notes.md", "extension": "md", "mime_type": "text/markdown", "size_bytes": 3, "sha256": "a".repeat(64)},
            {"artifact_id": "share-artifact-1", "download_url": "https://x/1", "logical_artifact_key": "key-share-artifact-1", "producer_product_turn_id": "share-product-turn-1", "artifact_version": 1, "state": "current", "ref": "witcode-artifact://share/share-artifact-1", "artifact_type": "md", "display_name": "notes.md", "extension": "md", "mime_type": "text/markdown", "size_bytes": 3, "sha256": "a".repeat(64)}
        ]);
        assert!(verify_conversation_share_integrity(
            &request_json["projection"]["rows"],
            None,
            &raw_artifacts,
            &request.integrity
        )
        .unwrap());
        let tampered = json!([{"artifact_id": "share-artifact-1"}]);
        assert!(!verify_conversation_share_integrity(
            &request_json["projection"]["rows"],
            None,
            &tampered,
            &request.integrity
        )
        .unwrap());
    }
}
