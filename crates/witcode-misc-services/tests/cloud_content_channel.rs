mod common;

use std::sync::Arc;

use base64::Engine;
use common::{
    args, direct_listen_error, error_message, sha256_hex, to_json, zip_store, Harness,
    MockResponse, MockServer, TempDir,
};
use serde_json::json;
use witcode_misc_services::{
    register_cloud_content_channel, validate_content_bundle_path, CloudContentChannel,
    CloudContentService, CloudContentServiceOptions, MarketingAsset, MarketingAssetRegistry,
};
use witcode_rpc::Value;
use witcode_shared::channels::service_channels::CLOUD_CONTENT;

const INDEX_HTML: &[u8] = b"<!doctype html><html><body>hello bundle</body></html>";
const APP_JS: &[u8] = b"console.log('bundle');";
const PNG_BYTES: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
];

#[tokio::test]
async fn cloud_content_prepare_read_and_release_round_trip() {
    let zip_bytes = zip_store(&[("index.html", INDEX_HTML), ("assets/app.js", APP_JS)]);
    let zip_sha = sha256_hex(&zip_bytes);
    let png_sha = sha256_hex(PNG_BYTES);
    let zip_for_server = zip_bytes.clone();
    let server = MockServer::start(move |request| match request.path() {
        "/bundle.zip" => MockResponse::bytes(200, "application/zip", zip_for_server.clone()),
        "/asset.png" => MockResponse::bytes(200, "image/png", PNG_BYTES.to_vec()),
        _ => MockResponse::text(404, "not found"),
    })
    .await;

    let temp = TempDir::new("cloud-content");
    let client = reqwest::Client::builder().build().expect("client");
    let registry = Arc::new(MarketingAssetRegistry::with_options(true, client.clone()));
    let bundle_url = format!("{}/bundle.zip", server.base_url);
    let media_src = format!("{}/asset.png", server.base_url);
    registry.allow(&MarketingAsset {
        src: bundle_url.clone(),
        sha256: zip_sha.clone(),
    });
    registry.allow(&MarketingAsset {
        src: media_src.clone(),
        sha256: png_sha.clone(),
    });

    let cache_root = temp.join("cache-root");
    let service = Arc::new(CloudContentService::new(
        CloudContentServiceOptions::new(cache_root.clone())
            .with_published_assets(Arc::clone(&registry))
            .with_client(client.clone()),
    ));
    let harness = Harness::new().await;
    register_cloud_content_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(CLOUD_CONTENT);

    let bundle_json = json!({
        "format": "zip",
        "url": bundle_url,
        "entry": "index.html",
        "sha256": zip_sha,
        "sizeBytes": zip_bytes.len(),
    });
    let first = to_json(
        &channel
            .call(
                "prepare",
                args(vec![json!({ "bundle": bundle_json.clone() })]),
            )
            .await
            .expect("prepare"),
    );
    let lease_one = first["leaseId"].as_str().expect("leaseId").to_owned();
    let url_one = first["url"].as_str().expect("url").to_owned();
    assert_eq!(first["cacheHit"], json!(false));
    assert!(url_one.starts_with("http://127.0.0.1:"));
    assert!(url_one.ends_with(&format!("/{lease_one}/index.html")));

    let parsed = url::Url::parse(&url_one).expect("lease url");
    let origin = parsed.origin().ascii_serialization();

    let response = client.get(&url_one).send().await.expect("fetch entry");
    assert_eq!(response.status().as_u16(), 200);
    let headers = response.headers().clone();
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert!(headers
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|csp| csp.contains("default-src 'none'")));
    assert_eq!(
        headers.get("referrer-policy").and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        response.bytes().await.expect("entry body").as_ref(),
        INDEX_HTML
    );

    let nested = client
        .get(format!("{origin}/{lease_one}/assets/app.js"))
        .send()
        .await
        .expect("fetch nested");
    assert_eq!(nested.status().as_u16(), 200);
    assert_eq!(nested.bytes().await.expect("nested body").as_ref(), APP_JS);

    // Second prepare reuses the extracted cache without downloading again.
    let second = to_json(
        &channel
            .call(
                "prepare",
                args(vec![json!({ "bundle": bundle_json.clone() })]),
            )
            .await
            .expect("second prepare"),
    );
    assert_eq!(second["cacheHit"], json!(true));
    let lease_two = second["leaseId"].as_str().expect("leaseId two").to_owned();
    assert_ne!(lease_one, lease_two);
    assert_eq!(server.requests_for_path("/bundle.zip").len(), 1);

    // readPublishedMedia returns a verified data URL and is cached.
    let media_input = json!({
        "asset": { "src": media_src, "sha256": png_sha },
        "kind": "image",
    });
    let data_url = match channel
        .call("readPublishedMedia", args(vec![media_input.clone()]))
        .await
        .expect("read media")
    {
        Value::String(text) => text,
        other => panic!("expected string, got {other:?}"),
    };
    let expected = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(PNG_BYTES)
    );
    assert_eq!(data_url, expected);
    let _ = channel
        .call("readPublishedMedia", args(vec![media_input]))
        .await
        .expect("cached media");
    assert_eq!(server.requests_for_path("/asset.png").len(), 1);

    let bad_kind = channel
        .call(
            "readPublishedMedia",
            args(vec![json!({
                "asset": { "src": format!("{}/asset.png", server.base_url), "sha256": png_sha },
                "kind": "audio",
            })]),
        )
        .await
        .expect_err("bad kind");
    assert_eq!(error_message(&bad_kind), "marketing_asset_type");

    // release removes the lease; the loopback server refuses the old URL.
    let released = channel
        .call("release", args(vec![json!({ "leaseId": lease_one })]))
        .await
        .expect("release");
    assert!(matches!(released, Value::Undefined));
    let after_release = client.get(&url_one).send().await.expect("fetch released");
    assert_eq!(after_release.status().as_u16(), 404);
    // The second lease remains valid.
    let still_valid = client
        .get(format!("{origin}/{lease_two}/index.html"))
        .send()
        .await
        .expect("second lease still valid");
    assert_eq!(still_valid.status().as_u16(), 200);
    // release is idempotent.
    channel
        .call("release", args(vec![json!({ "leaseId": lease_one })]))
        .await
        .expect("idempotent release");

    // Unknown method and event errors.
    let error = channel
        .call("nope", args(vec![]))
        .await
        .expect_err("method");
    assert_eq!(error_message(&error), "Method not found: nope");
    let direct = CloudContentChannel::new(Arc::clone(&service));
    let error = direct_listen_error(&direct, "onNope", Value::Undefined);
    assert_eq!(error_message(&error), "Event not found: onNope");

    service.dispose_all_and_wait().await;
    let after_dispose = channel
        .call(
            "prepare",
            args(vec![json!({ "bundle": bundle_json.clone() })]),
        )
        .await
        .expect_err("disposed");
    assert_eq!(error_message(&after_dispose), "cloud_content_disposed");
    let disabled_read = channel
        .call(
            "readPublishedMedia",
            args(vec![json!({
                "asset": { "src": format!("{}/asset.png", server.base_url), "sha256": png_sha },
                "kind": "image",
            })]),
        )
        .await
        .expect_err("disabled");
    assert_eq!(error_message(&disabled_read), "cloud_content_disabled");
    let stopped = client
        .get(format!("{origin}/{lease_two}/index.html"))
        .send()
        .await;
    assert!(stopped.is_err(), "lease server must stop after dispose");
}

#[tokio::test]
async fn cloud_content_rejects_untrusted_and_mismatched_bundles() {
    let zip_bytes = zip_store(&[("index.html", INDEX_HTML)]);
    let zip_sha = sha256_hex(&zip_bytes);
    let zip_for_server = zip_bytes.clone();
    let server = MockServer::start(move |request| match request.path() {
        "/bundle.zip" => MockResponse::bytes(200, "application/zip", zip_for_server.clone()),
        _ => MockResponse::text(404, "not found"),
    })
    .await;

    let temp = TempDir::new("cloud-content-errors");
    let client = reqwest::Client::builder().build().expect("client");
    let registry = Arc::new(MarketingAssetRegistry::with_options(true, client.clone()));
    let bundle_url = format!("{}/bundle.zip", server.base_url);
    registry.allow(&MarketingAsset {
        src: bundle_url.clone(),
        sha256: zip_sha.clone(),
    });
    // Mismatched digest is also allow-listed so the cache download path is reached.
    let wrong_sha = "0".repeat(64);
    registry.allow(&MarketingAsset {
        src: bundle_url.clone(),
        sha256: wrong_sha.clone(),
    });

    let service = Arc::new(CloudContentService::new(
        CloudContentServiceOptions::new(temp.join("cache"))
            .with_published_assets(Arc::clone(&registry))
            .with_client(client),
    ));
    let harness = Harness::new().await;
    register_cloud_content_channel(&harness.server, Arc::clone(&service));
    let channel = harness.channel(CLOUD_CONTENT);

    let untrusted = channel
        .call(
            "prepare",
            args(vec![json!({ "bundle": {
                "format": "zip",
                "url": "https://cdn.example.com/other.zip",
                "entry": "index.html",
                "sha256": zip_sha,
            } })]),
        )
        .await
        .expect_err("untrusted source");
    assert_eq!(error_message(&untrusted), "cloud_content_source");

    let bad_contract = channel
        .call(
            "prepare",
            args(vec![json!({ "bundle": {
                "format": "zip",
                "url": bundle_url.clone(),
                "entry": "index.html",
                "sha256": "not-a-sha",
            } })]),
        )
        .await
        .expect_err("bad contract");
    assert_eq!(error_message(&bad_contract), "bundle_contract");

    let integrity = channel
        .call(
            "prepare",
            args(vec![json!({ "bundle": {
                "format": "zip",
                "url": bundle_url.clone(),
                "entry": "index.html",
                "sha256": wrong_sha,
            } })]),
        )
        .await
        .expect_err("integrity mismatch");
    assert_eq!(error_message(&integrity), "bundle_integrity");

    // Bundle entry must exist inside the archive.
    let zip_sha_two = sha256_hex(&zip_bytes);
    registry.allow(&MarketingAsset {
        src: bundle_url.clone(),
        sha256: zip_sha_two.clone(),
    });
    let missing_entry = channel
        .call(
            "prepare",
            args(vec![json!({ "bundle": {
                "format": "zip",
                "url": bundle_url.clone(),
                "entry": "missing.html",
                "sha256": zip_bytes_sha(&zip_bytes),
            } })]),
        )
        .await
        .expect_err("missing entry");
    assert_eq!(error_message(&missing_entry), "bundle_entry_missing");

    // Path validation mirrors the upstream bundle path rules.
    assert!(validate_content_bundle_path("index.html").is_ok());
    assert!(validate_content_bundle_path("assets/app.js").is_ok());
    assert_eq!(
        validate_content_bundle_path("../escape.html"),
        Err("bundle_path")
    );
    assert_eq!(
        validate_content_bundle_path("a\\b.html"),
        Err("bundle_path")
    );
    assert_eq!(
        validate_content_bundle_path(".bundle.json"),
        Err("bundle_path")
    );
    assert_eq!(validate_content_bundle_path("CON.txt"), Err("bundle_path"));

    // No published assets => readPublishedMedia is disabled, not faked.
    let disabled = Arc::new(CloudContentService::new(CloudContentServiceOptions::new(
        temp.join("cache-disabled"),
    )));
    let disabled_harness = Harness::new().await;
    register_cloud_content_channel(&disabled_harness.server, disabled);
    let error = disabled_harness
        .channel(CLOUD_CONTENT)
        .call(
            "readPublishedMedia",
            args(vec![json!({
                "asset": {"src": "https://cdn.example.com/a.png", "sha256": "a".repeat(64)},
                "kind": "image",
            })]),
        )
        .await
        .expect_err("disabled");
    assert_eq!(error_message(&error), "cloud_content_disabled");
}

fn zip_bytes_sha(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}
