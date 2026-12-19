mod support;

use support::golden_data::serialization_cases;
use support::{decode_hex, encode_hex};
use witcode_rpc::serialization::{
    deserialize, deserialize_from_slice, serialize, serialize_to_vec, BufferReader, BufferWriter,
    DataType, DecodeError, Value, RPC_NESTED_UINT8_ARRAY_BASE64_KEY, RPC_NESTED_UINT8_ARRAY_MARKER,
};

#[test]
fn serialization_matches_upstream_golden_vectors() {
    for (name, value, expected_hex) in serialization_cases() {
        let expected = decode_hex(expected_hex);
        let actual = serialize_to_vec(&value);
        assert_eq!(
            encode_hex(&actual),
            expected_hex,
            "serialize mismatch for {name}"
        );
        let decoded = deserialize_from_slice(&expected)
            .unwrap_or_else(|error| panic!("deserialize failed for {name}: {error}"));
        assert_eq!(decoded, value, "deserialize mismatch for {name}");
        let reencoded = serialize_to_vec(&decoded);
        assert_eq!(reencoded, expected, "round-trip mismatch for {name}");
    }
}

#[test]
fn writer_reader_mirror_reference_interface() {
    let header = [
        Value::Int(100),
        Value::Int(7),
        Value::String("test".to_owned()),
        Value::String("echo".to_owned()),
    ];
    let mut writer = BufferWriter::new();
    serialize(&mut writer, &Value::Array(header.to_vec()));
    serialize(
        &mut writer,
        &Value::Object(vec![("a".to_owned(), Value::Int(1))]),
    );
    assert!(!writer.is_empty());
    assert_eq!(writer.len(), writer.as_slice().len());
    let bytes = writer.into_vec();

    let mut reader = BufferReader::new(&bytes);
    let decoded_header = deserialize(&mut reader).unwrap();
    assert_eq!(decoded_header, Value::Array(header.to_vec()));
    let decoded_body = deserialize(&mut reader).unwrap();
    assert_eq!(
        decoded_body,
        Value::Object(vec![("a".to_owned(), Value::Int(1))])
    );
    assert_eq!(reader.remaining(), 0);
    assert_eq!(reader.position(), bytes.len());
    assert_eq!(reader.read_u8(), Err(DecodeError::UnexpectedEof));
}

#[test]
fn large_payload_boundaries_roundtrip_with_three_byte_vql_lengths() {
    let big_string = "x".repeat(20_000);
    let big_buffer: Vec<u8> = (0..70_000).map(|index| (index % 251) as u8).collect();
    let value = Value::Array(vec![
        Value::String(big_string),
        Value::Buffer(big_buffer),
        Value::VSBuffer(vec![1, 2, 3]),
    ]);
    let bytes = serialize_to_vec(&value);
    // Array tag(4) len 3, then String tag(1) with VQL length 20000 = [0xa0, 0x9c, 0x01].
    assert_eq!(&bytes[..7], &[4, 3, 1, 0xa0, 0x9c, 0x01, b'x']);
    let decoded = deserialize_from_slice(&bytes).unwrap();
    assert_eq!(decoded, value);
    assert_eq!(serialize_to_vec(&decoded), bytes);
}

#[test]
fn large_array_roundtrip() {
    let items: Vec<Value> = (0..5_000).map(Value::Int).collect();
    let value = Value::Array(items);
    let bytes = serialize_to_vec(&value);
    // Array tag(4), VQL length 5000 = [0x88, 0x27]; first element Int tag(6) 0 = [6, 0].
    assert_eq!(&bytes[..5], &[4, 0x88, 0x27, 6, 0]);
    assert_eq!(deserialize_from_slice(&bytes).unwrap(), value);
}

#[test]
fn float_branch_matches_javascript_rules() {
    // `(1.0 | 0) === 1.0` in JS -> integer branch (tag 6).
    assert_eq!(
        serialize_to_vec(&Value::Float(1.0)),
        serialize_to_vec(&Value::Int(1))
    );
    assert_eq!(serialize_to_vec(&Value::Float(-0.0)), vec![6, 0]);
    // Non-finite numbers fall back to JSON, where JSON.stringify emits "null".
    let null_json = decode_hex("05046e756c6c");
    assert_eq!(serialize_to_vec(&Value::Float(f64::NAN)), null_json);
    assert_eq!(serialize_to_vec(&Value::Float(f64::INFINITY)), null_json);
    assert_eq!(
        serialize_to_vec(&Value::Float(f64::NEG_INFINITY)),
        null_json
    );
    assert_eq!(serialize_to_vec(&Value::Null), null_json);
    assert_eq!(
        serialize_to_vec(&Value::Bool(true)),
        decode_hex("050474727565")
    );
    assert_eq!(
        serialize_to_vec(&Value::Bool(false)),
        decode_hex("050566616c7365")
    );
}

#[test]
fn json_fallback_matches_json_stringify_edge_cases() {
    // undefined object entries are omitted; undefined array entries become null.
    let with_undefined = Value::Object(vec![
        ("a".to_owned(), Value::Undefined),
        ("b".to_owned(), Value::Int(1)),
        (
            "c".to_owned(),
            Value::Array(vec![Value::Undefined, Value::Int(2)]),
        ),
    ]);
    let decoded = deserialize_from_slice(&serialize_to_vec(&with_undefined)).unwrap();
    assert_eq!(
        decoded,
        Value::Object(vec![
            ("b".to_owned(), Value::Int(1)),
            (
                "c".to_owned(),
                Value::Array(vec![Value::Null, Value::Int(2)])
            ),
        ])
    );

    // Nested Uint8Array marker: exact two-key object with marker=true and string base64.
    let marker_object = Value::Object(vec![
        (RPC_NESTED_UINT8_ARRAY_MARKER.to_owned(), Value::Bool(true)),
        (
            RPC_NESTED_UINT8_ARRAY_BASE64_KEY.to_owned(),
            Value::String("AQI=".to_owned()),
        ),
    ]);
    assert_eq!(
        deserialize_from_slice(&serialize_to_vec(&marker_object)).unwrap(),
        Value::Buffer(vec![1, 2])
    );

    // VSBuffer nested in JSON fallback keeps its enumerable shape.
    let nested_vs_buffer = Value::Object(vec![("view".to_owned(), Value::VSBuffer(vec![1, 2, 3]))]);
    let decoded_nested = deserialize_from_slice(&serialize_to_vec(&nested_vs_buffer)).unwrap();
    assert_eq!(
        decoded_nested,
        Value::Object(vec![(
            "view".to_owned(),
            Value::Object(vec![
                ("buffer".to_owned(), Value::Buffer(vec![1, 2, 3])),
                ("byteLength".to_owned(), Value::Int(3)),
            ])
        )])
    );
}

#[test]
fn malformed_inputs_return_errors_without_panicking() {
    assert_eq!(decode_value(&[]), Err(DecodeError::UnexpectedEof));
    assert_eq!(decode_value(&[7]), Err(DecodeError::InvalidType(7)));
    assert_eq!(
        decode_value(&[DataType::String as u8, 5, b'a']),
        Err(DecodeError::UnexpectedEof)
    );
    assert_eq!(
        decode_value(&[DataType::String as u8, 1, 0xff]),
        Err(DecodeError::InvalidUtf8)
    );
    assert_eq!(
        decode_value(&[DataType::Buffer as u8, 0x80]),
        Err(DecodeError::UnexpectedEof)
    );
    assert_eq!(
        decode_value(&[DataType::Int as u8, 0x80, 0x80, 0x80, 0x80, 0x80]),
        Err(DecodeError::InvalidVql)
    );
    // Array claiming 3 elements with no body bytes.
    assert_eq!(
        decode_value(&[DataType::Array as u8, 3]),
        Err(DecodeError::UnexpectedEof)
    );
    assert!(matches!(
        decode_value(&[DataType::Object as u8, 1, b'{']),
        Err(DecodeError::InvalidJson(_))
    ));

    let invalid_marker = format!(
        r#"{{"{RPC_NESTED_UINT8_ARRAY_MARKER}":true,"{RPC_NESTED_UINT8_ARRAY_BASE64_KEY}":"!!!"}}"#
    );
    let mut bytes = vec![DataType::Object as u8, invalid_marker.len() as u8];
    bytes.extend_from_slice(invalid_marker.as_bytes());
    assert!(matches!(
        deserialize_from_slice(&bytes),
        Err(DecodeError::InvalidJson(_))
    ));
}

fn decode_value(bytes: &[u8]) -> Result<Value, DecodeError> {
    deserialize_from_slice(bytes)
}
