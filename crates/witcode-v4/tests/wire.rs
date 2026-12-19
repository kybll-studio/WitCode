//! Physical wire layer: CRC32 checksums, canonical base64, complete/fragment schema
//! validation, frame encoding (complete vs fragmented) and fragment re-assembly.

use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use witcode_v4::wire::{
    crc32_wire_bytes, decode_wire_base64, default_wire_measure, encode_topic_wire_frames,
    encode_wire_bytes_base64, is_valid_wire_base64, validate_topic_wire_frame,
    EncodeTopicWireFramesOptions, TopicFrameDeliveryKind, TopicWireFragmentAssembler,
    TopicWireFrame,
};

fn checksum(bytes: &[u8]) -> Value {
    json!({ "algorithm": "crc32", "value": crc32_wire_bytes(bytes) })
}

fn complete_frame(topic: &str, subscription_id: &str, nested: Value) -> Value {
    json!({
        "wireVersion": 3,
        "kind": "complete",
        "deliveryKind": "online",
        "logicalFrameId": "lf-1",
        "logicalFrameOrdinal": 1,
        "topic": topic,
        "subscriptionId": subscription_id,
        "frame": nested
    })
}

#[test]
fn crc32_matches_ieee_check_value_and_is_lowercase_hex() {
    assert_eq!(crc32_wire_bytes(b"123456789"), "cbf43926");
    assert_eq!(crc32_wire_bytes(b""), "00000000");
    let digest = crc32_wire_bytes(b"hello wire");
    assert_eq!(digest.len(), 8);
    assert!(digest
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
}

#[test]
fn base64_is_canonical_and_round_trips() {
    assert_eq!(encode_wire_bytes_base64(b""), "");
    // The schema requires at least one base64 group, so empty text is not valid wire base64.
    assert!(!is_valid_wire_base64(""));
    assert!(decode_wire_base64("").is_none());
    for length in 1..=12 {
        let bytes: Vec<u8> = (0..length).map(|index| (index * 29 + 7) as u8).collect();
        let encoded = encode_wire_bytes_base64(&bytes);
        assert!(is_valid_wire_base64(&encoded), "len {length}: {encoded}");
        assert_eq!(
            decode_wire_base64(&encoded).as_deref(),
            Some(bytes.as_slice())
        );
    }
    assert_eq!(encode_wire_bytes_base64(b"{\"a\":1}"), "eyJhIjoxfQ==");
    assert_eq!(
        decode_wire_base64("eyJhIjoxfQ=="),
        Some(b"{\"a\":1}".to_vec())
    );

    for invalid in [
        "AAA",   // shorter than 4
        "AAAAA", // length not multiple of 4
        "AA=A",  // padding not at the end
        "A===",  // padding before position 2
        "====",  // only padding
        "AA-A",  // non-alphabet character
        "AA A",  // whitespace
    ] {
        assert!(
            !is_valid_wire_base64(invalid),
            "{invalid} should be invalid"
        );
        assert!(decode_wire_base64(invalid).is_none());
    }
    // '=' padding only allowed in the final 4-char group positions 2 and 3.
    assert!(is_valid_wire_base64("AA=="));
    assert!(is_valid_wire_base64("AAA="));
    assert!(!is_valid_wire_base64("AA==AAAA"));
}

#[test]
fn complete_frame_schema_requires_matching_nested_topic_and_subscription() {
    let nested = json!({
        "topic": "conversation/session-1",
        "subscriptionId": "sub-1",
        "fromSeq": 0,
        "toSeq": 1,
        "sentAt": 100,
        "payload": { "kind": "deltas", "deltas": [] }
    });
    let valid = complete_frame("conversation/session-1", "sub-1", nested.clone());
    assert!(validate_topic_wire_frame(&valid).is_ok());

    let mut wrong_topic = valid.clone();
    wrong_topic["topic"] = json!("conversation/session-2");
    assert!(validate_topic_wire_frame(&wrong_topic).is_err());

    let mut wrong_subscription = valid.clone();
    wrong_subscription["subscriptionId"] = json!("sub-2");
    assert!(validate_topic_wire_frame(&wrong_subscription).is_err());

    let mut wrong_version = valid.clone();
    wrong_version["wireVersion"] = json!(2);
    assert!(validate_topic_wire_frame(&wrong_version).is_err());

    let mut zero_ordinal = valid.clone();
    zero_ordinal["logicalFrameOrdinal"] = json!(0);
    assert!(validate_topic_wire_frame(&zero_ordinal).is_err());

    let mut bad_delivery = valid.clone();
    bad_delivery["deliveryKind"] = json!("resume");
    assert!(validate_topic_wire_frame(&bad_delivery).is_err());

    let mut extra_key = valid.clone();
    extra_key["extra"] = json!(true);
    assert!(validate_topic_wire_frame(&extra_key).is_err());

    let mut missing_frame = valid;
    missing_frame.as_object_mut().unwrap().remove("frame");
    assert!(validate_topic_wire_frame(&missing_frame).is_err());
}

#[test]
fn fragment_frame_schema_boundaries() {
    let logical = b"{\"x\":12}";
    let data = encode_wire_bytes_base64(logical);
    let valid_fragment = json!({
        "wireVersion": 3,
        "kind": "fragment",
        "deliveryKind": "recovery",
        "logicalFrameId": "lf-9",
        "logicalFrameOrdinal": 2,
        "topic": "conversation/session-1",
        "subscriptionId": "sub-1",
        "fragmentIndex": 0,
        "fragmentCount": 1,
        "logicalBytes": logical.len(),
        "checksum": checksum(logical),
        "dataBase64": data
    });
    assert!(validate_topic_wire_frame(&valid_fragment).is_ok());

    let mutate = |key: &str, value: Value| {
        let mut fragment = valid_fragment.clone();
        fragment[key] = value;
        validate_topic_wire_frame(&fragment)
    };
    // fragmentIndex < fragmentCount.
    assert!(mutate("fragmentIndex", json!(1)).is_err());
    // fragmentCount <= 1024 and <= logicalBytes.
    assert!(mutate("fragmentCount", json!(1025)).is_err());
    assert!(mutate("fragmentCount", json!(0)).is_err());
    let mut too_many = valid_fragment.clone();
    too_many["fragmentCount"] = json!(logical.len() as i64 + 1);
    too_many["fragmentIndex"] = json!(0);
    assert!(validate_topic_wire_frame(&too_many).is_err());
    // logicalBytes > 0.
    assert!(mutate("logicalBytes", json!(0)).is_err());
    // checksum format: lowercase 8-hex only with crc32 algorithm.
    assert!(mutate(
        "checksum",
        json!({ "algorithm": "crc32", "value": "CBF43926" })
    )
    .is_err());
    assert!(mutate(
        "checksum",
        json!({ "algorithm": "crc32", "value": "cbf4392" })
    )
    .is_err());
    assert!(mutate(
        "checksum",
        json!({ "algorithm": "sha256", "value": "cbf43926" })
    )
    .is_err());
    // base64 must be canonical and min length 4.
    assert!(mutate("dataBase64", json!("AAA")).is_err());
    assert!(mutate("dataBase64", json!("AA=A")).is_err());
}

#[test]
fn encode_complete_frame_when_under_physical_limit() {
    let frame = json!({
        "topic": "conversation/session-1",
        "subscriptionId": "sub-1",
        "seq": 4
    });
    let options = EncodeTopicWireFramesOptions::<Value> {
        delivery_kind: TopicFrameDeliveryKind::Online,
        topic: "conversation/session-1".to_string(),
        subscription_id: "sub-1".to_string(),
        logical_frame_id: "lf-1".to_string(),
        logical_frame_ordinal: 1,
        max_physical_frame_bytes: None,
        max_assembly_bytes: None,
        measure_physical_frame_bytes: Box::new(default_wire_measure::<Value>),
    };
    let frames = encode_topic_wire_frames(&frame, &options).unwrap();
    assert_eq!(frames.len(), 1);
    assert!(matches!(frames[0], TopicWireFrame::Complete { .. }));
    let wire_value = serde_json::to_value(&frames[0]).unwrap();
    assert_eq!(wire_value["kind"], json!("complete"));
    assert_eq!(wire_value["wireVersion"], json!(3));
    assert_eq!(wire_value["deliveryKind"], json!("online"));
    assert_eq!(wire_value["frame"], frame);
    assert!(validate_topic_wire_frame(&wire_value).is_ok());
}

#[test]
fn encode_fragments_and_assembler_reassembles_out_of_order() {
    let big_text = "abcdefghij".repeat(200);
    let frame = json!({
        "topic": "conversation/session-1",
        "subscriptionId": "sub-1",
        "payload": big_text
    });
    let options = EncodeTopicWireFramesOptions::<Value> {
        delivery_kind: TopicFrameDeliveryKind::Recovery,
        topic: "conversation/session-1".to_string(),
        subscription_id: "sub-1".to_string(),
        logical_frame_id: "lf-frag".to_string(),
        logical_frame_ordinal: 3,
        max_physical_frame_bytes: Some(800),
        max_assembly_bytes: None,
        measure_physical_frame_bytes: Box::new(default_wire_measure::<Value>),
    };
    let frames = encode_topic_wire_frames(&frame, &options).unwrap();
    assert!(
        frames.len() > 1,
        "frame must split under 800 byte physical cap"
    );
    let values: Vec<Value> = frames
        .iter()
        .map(|wire| serde_json::to_value(wire).unwrap())
        .collect();
    for (index, value) in values.iter().enumerate() {
        assert_eq!(value["kind"], json!("fragment"));
        assert_eq!(value["fragmentIndex"], json!(index as i64));
        assert_eq!(value["fragmentCount"], json!(values.len() as i64));
        assert_eq!(value["deliveryKind"], json!("recovery"));
        assert!(
            validate_topic_wire_frame(value).is_ok(),
            "fragment {index} schema"
        );
        let measured = serde_json::to_vec(value).unwrap().len();
        assert!(measured <= 800, "fragment {index} is {measured} bytes");
    }

    let mut assembler = TopicWireFragmentAssembler::new();
    let mut completed = None;
    for value in values.iter().rev() {
        if let Some(result) = assembler.push(value).unwrap() {
            assert!(completed.is_none(), "must complete exactly once");
            completed = Some(result);
        }
        if completed.is_some() {
            break;
        }
    }
    let completed = completed.expect("all fragments assembled");
    assert_eq!(assembler.pending_count(), 0);
    assert!(validate_topic_wire_frame(&completed).is_ok());
    assert_eq!(completed["kind"], json!("complete"));
    assert_eq!(completed["logicalFrameId"], json!("lf-frag"));
    assert_eq!(completed["frame"], frame);

    // Push helper finishes immediately for a complete wire frame.
    let mut passthrough = TopicWireFragmentAssembler::new();
    let complete = complete_frame("conversation/session-1", "sub-1", json!({ "ok": true }));
    assert_eq!(passthrough.push(&complete).unwrap(), Some(complete.clone()));
    assert_eq!(passthrough.pending_count(), 0);
}

#[test]
fn assembler_rejects_duplicate_inconsistent_and_corrupt_fragments() {
    let mut assembler = TopicWireFragmentAssembler::new();
    let logical = b"{\"x\":12}";
    let fragment = json!({
        "wireVersion": 3,
        "kind": "fragment",
        "deliveryKind": "online",
        "logicalFrameId": "lf-bad",
        "logicalFrameOrdinal": 1,
        "topic": "conversation/session-1",
        "subscriptionId": "sub-1",
        "fragmentIndex": 0,
        "fragmentCount": 1,
        "logicalBytes": logical.len(),
        "checksum": { "algorithm": "crc32", "value": "00000000" },
        "dataBase64": encode_wire_bytes_base64(logical)
    });
    assert_eq!(
        assembler.push(&fragment),
        Err("checksum mismatch".to_string())
    );
    assert_eq!(assembler.pending_count(), 0);

    // Corrupt data with a well-formed checksum but wrong bytes fails checksum.
    let mut wrong_bytes = fragment.clone();
    wrong_bytes["checksum"] = checksum(logical);
    wrong_bytes["dataBase64"] = json!(encode_wire_bytes_base64(b"{\"x\":13}"));
    assert_eq!(
        assembler.push(&wrong_bytes),
        Err("checksum mismatch".to_string())
    );

    // Two-fragment assembly: identical retransmission is idempotent, conflicts reject.
    let mut first_half = fragment.clone();
    first_half["fragmentCount"] = json!(2);
    first_half["logicalBytes"] = json!(2);
    first_half["fragmentIndex"] = json!(0);
    first_half["dataBase64"] = json!(encode_wire_bytes_base64(b"{}"));
    // logicalBytes=2 == fragmentCount=2 is allowed.
    first_half["checksum"] = checksum(b"{}");
    assert_eq!(assembler.push(&first_half).unwrap(), None);
    assert_eq!(assembler.push(&first_half).unwrap(), None);
    assert_eq!(assembler.pending_count(), 1);
    let mut conflicting = first_half.clone();
    conflicting["dataBase64"] = json!(encode_wire_bytes_base64(b"[]"));
    assert_eq!(
        assembler.push(&conflicting),
        Err("conflicting duplicate fragmentIndex".to_string())
    );
    assert_eq!(assembler.pending_count(), 0);
}

#[test]
fn encode_enforces_logical_assembly_and_physical_limits() {
    let frame = json!({ "payload": "x".repeat(512) });
    let mut options = EncodeTopicWireFramesOptions::<Value> {
        delivery_kind: TopicFrameDeliveryKind::Initial,
        topic: "conversation/session-1".to_string(),
        subscription_id: "sub-1".to_string(),
        logical_frame_id: "lf-limits".to_string(),
        logical_frame_ordinal: 1,
        max_physical_frame_bytes: None,
        max_assembly_bytes: Some(16),
        measure_physical_frame_bytes: Box::new(default_wire_measure::<Value>),
    };
    let error = encode_topic_wire_frames(&frame, &options).unwrap_err();
    assert_eq!(error.0, "proto.frameAssemblyTooLarge");

    options.max_assembly_bytes = None;
    options.max_physical_frame_bytes = Some(10);
    let error = encode_topic_wire_frames(&frame, &options).unwrap_err();
    assert_eq!(error.0, "proto.frameEnvelopeTooLarge");

    // Zero limits are invalid.
    options.max_physical_frame_bytes = Some(0);
    options.max_assembly_bytes = None;
    let error = encode_topic_wire_frames(&frame, &options).unwrap_err();
    assert_eq!(error.0, "proto.invalidLimit.maxPhysicalFrameBytes");

    assert!(validate_topic_wire_frame(&json!({ "wireVersion": 3 })).is_err());
    assert_eq!(is_valid_wire_base64("AAAA"), true);
}
