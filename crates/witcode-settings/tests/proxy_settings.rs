//! Pure logic and real local-socket tests for shared proxy settings.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;
use witcode_settings::proxy::{
    build_http_client, is_loopback_url, load_proxy_settings_from_files, ProxyConfigErrorKind,
    ProxySettings,
};

const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIDADCCAeigAwIBAgIUFJaA5x5LNFdskUuVjdHhQP951vEwDQYJKoZIhvcNAQEL
BQAwIDEeMBwGA1UEAwwVV2l0Q29kZSBQcm94eSBUZXN0IENBMB4XDTI2MTIxNzEw
NDEzOFoXDTM2MTIxNDEwNDEzOFowIDEeMBwGA1UEAwwVV2l0Q29kZSBQcm94eSBU
ZXN0IENBMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAsnzI+iXXSHDV
mIWyZ3ffB0PUBWIQeVXrhRux6bxv+tMQ0TVTmLnzW+DQ2+8rQZ7q8XnXKmevJaVb
98HLBUYXVJEZmSgtLwhCZO9GrZnAMQQsN02sRGip8x9F+w9WyxwLhY8mMkD6rTRs
TrqmyULsl8Oan/Pnyl7GNRzNQfqQ2TwF7YPiIOkb8WDmYJTywFFQ098AcqIgxnc9
YkWulV0nfiufEZb3xvCzi2lM3irs7H6vZIzDOlPDH6q1d62wlQQlksoe2addXJG6
Yi1lUAEze+dxZQPQBh0WDWGTxwp7tU3oZghsnauZRFXwmtxVsNIwO3+/txoqfA0F
hVvc/WdRHwIDAQABozIwMDAdBgNVHQ4EFgQUyznuOz8cmhZ2R4y8mV/2Yo27Fbkw
DwYDVR0TAQH/BAUwAwEB/zANBgkqhkiG9w0BAQsFAAOCAQEAPyv1ZulTT+/XOK//
Wx/CM/wJ2U/aLtF0dJm6x7DISk2RE+Ypqq8mkYoNhxFarRoY4INLaKk1xWY0T4qS
p3Zvd8X49nC5gECc7WX8F07zRNOobEidd6XophX3INjX4Z+bBblClxgNUTTjXiMt
CDsKVCQ3JB9ajJlzfuhPF64gZW2t1reA0SU4zaY8pQfrbesiRdiAhF9oqSgQlKrk
k0BA6DnAX0cEAV5vUJf8+jfVHkj2hc1k2JShVum+FrZwrR/DGbvCzRW0ELajl9za
0gFeoye99DRXZeH7uT5dTGKBsK0zDnNq+DTmm3Aduj9rbW6jswF9bYSzXX6lvpFO
WtYVfA==
-----END CERTIFICATE-----
";

#[test]
fn loopback_url_matches_ipv4_ipv6_mapped_and_localhost_with_ports() {
    for loopback in [
        "http://127.0.0.1/",
        "http://127.0.0.1:8080/",
        "http://127.8.9.10:1234/probe",
        "http://[::1]/",
        "http://[::1]:8443/probe",
        "http://[::ffff:127.0.0.1]/",
        "http://[::ffff:127.0.0.1]:8080/probe",
        "http://[::ffff:127.1.2.3]:9000/",
        "http://localhost/",
        "http://localhost:3000/",
        "http://sub.localhost:3000/",
    ] {
        let url = Url::parse(loopback).unwrap();
        assert!(is_loopback_url(&url), "{loopback} should be loopback");
    }

    for remote in [
        "http://128.0.0.1/",
        "http://[::ffff:10.0.0.1]:8080/",
        "http://[2001:db8::1]:443/",
        "http://notlocalhost:3000/",
        "http://localhost.example.com/",
    ] {
        let url = Url::parse(remote).unwrap();
        assert!(!is_loopback_url(&url), "{remote} should not be loopback");
    }
}

#[test]
fn blank_values_are_unconfigured_and_http_proxy_applies_to_both_schemes() {
    let blank = ProxySettings::from_values(Some("  "), Some(" , \t"), Some("\n"))
        .expect("blank settings are valid");
    assert!(!blank.has_proxy());
    assert!(!blank.has_custom_ca());
    assert!(blank.no_proxy().is_empty());
    assert_eq!(blank, ProxySettings::none());

    let map = json!({
        "httpProxy": " 127.0.0.1:7890 ",
        "httpProxyNoProxy": null,
        "httpProxyCaCertPath": "",
    })
    .as_object()
    .cloned()
    .unwrap();
    let settings = ProxySettings::from_settings(&map).expect("settings parse");
    assert!(settings.has_proxy());
    assert_eq!(
        settings.redacted_proxy_url().as_deref(),
        Some("http://127.0.0.1:7890")
    );
    // httpProxy is used for both HTTP and HTTPS destination traffic.
    assert!(settings.uses_proxy_for(&Url::parse("http://example.com/a").unwrap()));
    assert!(settings.uses_proxy_for(&Url::parse("https://example.com/a").unwrap()));
    assert!(!settings.uses_proxy_for(&Url::parse("ftp://example.com/a").unwrap()));

    let explicit =
        ProxySettings::from_values(Some("https://proxy.example.com:8443"), None, None).unwrap();
    assert_eq!(explicit.proxy_url().unwrap().scheme(), "https");
    assert!(explicit.uses_proxy_for(&Url::parse("http://plain.example/").unwrap()));
    assert!(explicit.uses_proxy_for(&Url::parse("https://secure.example/").unwrap()));
}

#[test]
fn proxy_credentials_are_accepted_but_never_echoed() {
    let settings = ProxySettings::from_values(
        Some("http://alice:supersecret@proxy.local:8080"),
        None,
        None,
    )
    .expect("credentials in proxy URL follow reqwest semantics");
    assert!(settings.has_proxy());
    assert_eq!(
        settings.redacted_proxy_url().as_deref(),
        Some("http://***@proxy.local:8080")
    );
    let debug = format!("{settings:?}");
    assert!(!debug.contains("alice"), "debug leaked username: {debug}");
    assert!(
        !debug.contains("supersecret"),
        "debug leaked password: {debug}"
    );
    assert!(debug.contains("***@proxy.local:8080"));

    let error =
        ProxySettings::from_values(Some("ftp://alice:supersecret@proxy.local:8080"), None, None)
            .expect_err("unsupported proxy scheme must fail");
    assert_eq!(error.kind(), ProxyConfigErrorKind::UnsupportedProxyScheme);
    let rendered = error.to_string();
    assert!(
        !rendered.contains("alice"),
        "error leaked username: {rendered}"
    );
    assert!(
        !rendered.contains("supersecret"),
        "error leaked password: {rendered}"
    );
}

#[test]
fn invalid_proxy_urls_and_field_types_are_rejected() {
    for value in [
        "http://",
        "http://:8080",
        "http://host:99999",
        "ftp://proxy.local:21",
        "http://proxy.local:8080/path",
        "http://proxy.local:8080/?query=1",
        "http://proxy.local:8080/#fragment",
    ] {
        let error = ProxySettings::from_values(Some(value), None, None)
            .expect_err("invalid proxy URL must fail");
        assert!(
            matches!(
                error.kind(),
                ProxyConfigErrorKind::InvalidProxyUrl
                    | ProxyConfigErrorKind::UnsupportedProxyScheme
            ),
            "unexpected kind for {value}: {:?}",
            error.kind()
        );
    }
    for (key, value) in [
        ("httpProxy", json!(123)),
        ("httpProxyNoProxy", json!(true)),
        ("httpProxyCaCertPath", json!(["a"])),
    ] {
        let map = json!({ key: value }).as_object().cloned().unwrap();
        let error = ProxySettings::from_settings(&map).expect_err("wrong type must fail");
        assert_eq!(error.kind(), ProxyConfigErrorKind::SettingType);
        assert!(error.to_string().contains(key));
    }
}

#[test]
fn socks_proxy_schemes_parse_and_respect_allow_socks() {
    for value in [
        "socks4://127.0.0.1:1080",
        "socks4a://127.0.0.1:1080",
        "socks5://127.0.0.1:1080",
        "socks5h://127.0.0.1:1080",
    ] {
        let settings = ProxySettings::from_values(Some(value), None, None)
            .unwrap_or_else(|error| panic!("{value} should parse: {error}"));
        assert!(settings.has_proxy());
        let error = build_http_client(&settings, false, |builder| builder)
            .expect_err("socks rejected when unsupported");
        assert_eq!(error.kind(), ProxyConfigErrorKind::UnsupportedProxyScheme);
        // witcode-settings enables reqwest's `socks` feature, so allowing socks builds a client.
        build_http_client(&settings, true, |builder| builder)
            .unwrap_or_else(|error| panic!("{value} should build with socks enabled: {error}"));
    }
}

#[test]
fn no_proxy_matching_covers_separators_wildcards_suffixes_ports_ips_and_cidr() {
    let settings = ProxySettings::from_values(
        Some("http://127.0.0.1:7890"),
        Some(
            "localhost, 127.0.0.1 .example.com,*.corp.com example.com:8080 [::1]:8443 \
             10.0.0.0/8,fd00::/8 192.168.1.5:9000",
        ),
        None,
    )
    .expect("no_proxy parse");
    assert_eq!(
        settings.no_proxy(),
        [
            "localhost",
            "127.0.0.1",
            ".example.com",
            "*.corp.com",
            "example.com:8080",
            "[::1]:8443",
            "10.0.0.0/8",
            "fd00::/8",
            "192.168.1.5:9000",
        ]
    );

    for bypassed in [
        "http://localhost:3000/",
        "http://sub.localhost/",
        "http://127.0.0.1:1234/",
        "http://a.example.com/",
        "http://example.com/",
        "http://example.com:8081/",
        "https://api.corp.com/",
        "http://example.com:8080/",
        "http://[::1]:8443/",
        "http://10.1.2.3:9999/",
        "http://[fd00::1]:1234/",
        "http://192.168.1.5:9000/",
    ] {
        let url = Url::parse(bypassed).unwrap();
        assert!(
            settings.no_proxy_matches(&url),
            "{bypassed} should match no_proxy"
        );
        assert!(
            !settings.uses_proxy_for(&url),
            "{bypassed} should bypass the proxy"
        );
    }

    for proxied in [
        "http://notexample.com/",
        "http://evilcorp.com/",
        "http://8.8.8.8/",
        "http://[::1]:9999/",
        "http://192.168.1.5:9001/",
        "http://11.0.0.1/",
        "http://[fe80::1]/",
    ] {
        let url = Url::parse(proxied).unwrap();
        assert!(
            !settings.no_proxy_matches(&url),
            "{proxied} should not match no_proxy"
        );
        assert!(
            settings.uses_proxy_for(&url),
            "{proxied} should use the proxy"
        );
    }

    let port_specific = ProxySettings::from_values(
        Some("http://127.0.0.1:7890"),
        Some("example.com:8080 [::1]:8443 192.168.1.5:9000"),
        None,
    )
    .unwrap();
    for bypassed in [
        "http://example.com:8080/",
        "http://[::1]:8443/",
        "http://192.168.1.5:9000/",
    ] {
        assert!(!port_specific.uses_proxy_for(&Url::parse(bypassed).unwrap()));
    }
    for proxied in [
        "http://example.com/",
        "http://example.com:8081/",
        "http://[::1]:8444/",
        "http://192.168.1.5/",
    ] {
        assert!(port_specific.uses_proxy_for(&Url::parse(proxied).unwrap()));
    }

    let wildcard =
        ProxySettings::from_values(Some("http://127.0.0.1:7890"), Some("*"), None).unwrap();
    assert!(!wildcard.uses_proxy_for(&Url::parse("https://anything.example/").unwrap()));

    let bare_ipv6 =
        ProxySettings::from_values(Some("http://127.0.0.1:7890"), Some("::1"), None).unwrap();
    assert!(!bare_ipv6.uses_proxy_for(&Url::parse("http://[::1]:1234/").unwrap()));

    for invalid in [
        "example.com:abc",
        "example.com:0",
        "example.com:70000",
        "[::1",
        "10.0.0.0/33",
        "fd00::/129",
        "foo*bar.com",
        "http://example.com",
        "..example.com",
    ] {
        let error = ProxySettings::from_values(Some("http://127.0.0.1:7890"), Some(invalid), None)
            .expect_err("invalid no_proxy entry must fail");
        assert_eq!(
            error.kind(),
            ProxyConfigErrorKind::InvalidNoProxy,
            "unexpected kind for {invalid}"
        );
    }
}

#[test]
fn ca_certificate_path_validation_fail_closed() {
    let dir = tempfile::tempdir().unwrap();

    let missing_path = dir.path().join("missing-ca.pem");
    let missing = ProxySettings::from_values(None, None, missing_path.to_str()).unwrap();
    let error = build_http_client(&missing, true, |builder| builder)
        .expect_err("missing CA file must fail");
    assert_eq!(error.kind(), ProxyConfigErrorKind::CertificateFile);
    assert!(error.to_string().contains("httpProxyCaCertPath"));

    let directory = ProxySettings::from_values(None, None, dir.path().to_str()).unwrap();
    let error = build_http_client(&directory, true, |builder| builder)
        .expect_err("directory CA path must fail");
    assert_eq!(error.kind(), ProxyConfigErrorKind::CertificateFile);

    let empty_path = dir.path().join("empty.pem");
    std::fs::write(&empty_path, b"").unwrap();
    let empty = ProxySettings::from_values(None, None, empty_path.to_str()).unwrap();
    let error =
        build_http_client(&empty, true, |builder| builder).expect_err("empty CA file must fail");
    assert_eq!(error.kind(), ProxyConfigErrorKind::InvalidCertificate);

    let text_path = dir.path().join("not-a-cert.pem");
    std::fs::write(&text_path, b"this is not a certificate\n").unwrap();
    let text = ProxySettings::from_values(None, None, text_path.to_str()).unwrap();
    let error =
        build_http_client(&text, true, |builder| builder).expect_err("non-PEM CA file must fail");
    assert_eq!(error.kind(), ProxyConfigErrorKind::InvalidCertificate);

    let key_path = dir.path().join("private-key.pem");
    std::fs::write(
        &key_path,
        b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    let key = ProxySettings::from_values(None, None, key_path.to_str()).unwrap();
    let error = build_http_client(&key, true, |builder| builder)
        .expect_err("PEM without certificate block must fail");
    assert_eq!(error.kind(), ProxyConfigErrorKind::InvalidCertificate);

    let bad_base64_path = dir.path().join("bad-base64.pem");
    std::fs::write(
        &bad_base64_path,
        b"-----BEGIN CERTIFICATE-----\nnot-base64!!\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    let bad_base64 = ProxySettings::from_values(None, None, bad_base64_path.to_str()).unwrap();
    let error = build_http_client(&bad_base64, true, |builder| builder)
        .expect_err("invalid PEM encoding must fail");
    assert_eq!(error.kind(), ProxyConfigErrorKind::InvalidCertificate);

    let garbage_der_path = dir.path().join("garbage-der.pem");
    std::fs::write(
        &garbage_der_path,
        b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    let garbage_der = ProxySettings::from_values(None, None, garbage_der_path.to_str()).unwrap();
    let error = build_http_client(&garbage_der, true, |builder| builder)
        .expect_err("non-certificate DER payload must fail during client build");
    assert_eq!(error.kind(), ProxyConfigErrorKind::ClientBuild);
    assert!(error.to_string().contains("httpProxyCaCertPath"));

    let valid_path = dir.path().join("valid-ca.pem");
    std::fs::write(&valid_path, TEST_CA_PEM).unwrap();
    let valid = ProxySettings::from_values(None, None, valid_path.to_str()).unwrap();
    assert!(valid.has_custom_ca());
    assert!(!valid.has_proxy());
    build_http_client(&valid, true, |builder| builder).expect("valid CA certificate builds");
}

#[test]
fn settings_file_loading_relocation_and_failure_modes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let missing =
        load_proxy_settings_from_files(&root.join("a/setting.json"), &root.join("b/setting.json"))
            .unwrap();
    assert_eq!(missing, ProxySettings::none());

    let setting_dir = root.join("data/.witcode/v2");
    std::fs::create_dir_all(&setting_dir).unwrap();
    let setting_file = setting_dir.join("setting.json");
    std::fs::write(
        &setting_file,
        serde_json::to_vec(&json!({
            "httpProxy": "http://127.0.0.1:7890",
            "httpProxyNoProxy": "localhost, .internal",
            "httpProxyCaCertPath": root.join("ca.pem").to_string_lossy(),
        }))
        .unwrap(),
    )
    .unwrap();
    let loaded =
        load_proxy_settings_from_files(&setting_file, &root.join("unused/setting.json")).unwrap();
    assert_eq!(
        loaded.redacted_proxy_url().as_deref(),
        Some("http://127.0.0.1:7890")
    );
    assert_eq!(loaded.no_proxy(), ["localhost", ".internal"]);
    assert_eq!(loaded.ca_cert_path(), Some(root.join("ca.pem").as_path()));

    // Bootstrap pointer carrying only `dataBaseDir` resolves the relocated file.
    let relocated_base = root.join("relocated");
    let relocated_dir = relocated_base.join(".witcode/v2");
    std::fs::create_dir_all(&relocated_dir).unwrap();
    std::fs::write(
        relocated_dir.join("setting.json"),
        serde_json::to_vec(&json!({"httpProxy": "http://10.0.0.1:3128"})).unwrap(),
    )
    .unwrap();
    let bootstrap_file = root.join("home/.witcode/v2/setting.json");
    std::fs::create_dir_all(bootstrap_file.parent().unwrap()).unwrap();
    std::fs::write(
        &bootstrap_file,
        serde_json::to_vec(&json!({"dataBaseDir": relocated_base.to_string_lossy()})).unwrap(),
    )
    .unwrap();
    let relocated =
        load_proxy_settings_from_files(&root.join("no-data-dir/setting.json"), &bootstrap_file)
            .unwrap();
    assert_eq!(
        relocated.redacted_proxy_url().as_deref(),
        Some("http://10.0.0.1:3128")
    );

    let invalid_json_file = root.join("invalid.json");
    std::fs::write(&invalid_json_file, b"{not json").unwrap();
    let error = load_proxy_settings_from_files(&invalid_json_file, &root.join("none.json"))
        .expect_err("invalid JSON must fail closed");
    assert_eq!(error.kind(), ProxyConfigErrorKind::SettingsFile);

    let non_object_file = root.join("array.json");
    std::fs::write(&non_object_file, b"[]").unwrap();
    let error = load_proxy_settings_from_files(&non_object_file, &root.join("none.json"))
        .expect_err("non-object settings must fail closed");
    assert_eq!(error.kind(), ProxyConfigErrorKind::SettingsFile);

    let wrong_type_file = root.join("wrong-type.json");
    std::fs::write(&wrong_type_file, br#"{"httpProxy": 42}"#).unwrap();
    let error = load_proxy_settings_from_files(&wrong_type_file, &root.join("none.json"))
        .expect_err("non-string proxy value must fail");
    assert_eq!(error.kind(), ProxyConfigErrorKind::SettingType);
}

async fn read_request_head(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    Some(String::from_utf8_lossy(&buffer).to_string())
}

fn response_for(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn start_text_server(body: &'static str, requests: Arc<Mutex<Vec<String>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let requests = Arc::clone(&requests);
            tokio::spawn(async move {
                if let Some(head) = read_request_head(&mut stream).await {
                    let request_line = head.lines().next().unwrap_or("").to_owned();
                    requests.lock().unwrap().push(request_line);
                    let _ = stream.write_all(response_for(body).as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn real_socket_http_request_goes_through_proxy_and_no_proxy_connects_directly() {
    let origin_requests = Arc::new(Mutex::new(Vec::new()));
    let proxy_requests = Arc::new(Mutex::new(Vec::new()));
    let origin_addr = start_text_server("direct", Arc::clone(&origin_requests)).await;
    let proxy_addr = start_text_server("proxied", Arc::clone(&proxy_requests)).await;
    let target_url = format!("http://{origin_addr}/hello?x=1");

    let proxied_settings =
        ProxySettings::from_values(Some(&format!("http://{proxy_addr}")), None, None).unwrap();
    let client = build_http_client(&proxied_settings, true, |builder| {
        builder.timeout(Duration::from_secs(10))
    })
    .expect("proxy client builds");
    let body = client
        .get(&target_url)
        .send()
        .await
        .expect("request through proxy")
        .text()
        .await
        .unwrap();
    assert_eq!(body, "proxied");
    let proxy_log = proxy_requests.lock().unwrap().clone();
    assert_eq!(proxy_log.len(), 1, "proxy should receive the request");
    assert_eq!(
        proxy_log[0],
        format!("GET {target_url} HTTP/1.1"),
        "HTTP proxy requests must use the absolute URI form"
    );
    assert!(origin_requests.lock().unwrap().is_empty());

    let bypass_settings = ProxySettings::from_values(
        Some(&format!("http://{proxy_addr}")),
        Some("127.0.0.1, localhost"),
        None,
    )
    .unwrap();
    let direct_client = build_http_client(&bypass_settings, true, |builder| {
        builder.timeout(Duration::from_secs(10))
    })
    .expect("no_proxy client builds");
    let direct_body = direct_client
        .get(&target_url)
        .send()
        .await
        .expect("direct request")
        .text()
        .await
        .unwrap();
    assert_eq!(direct_body, "direct");
    assert_eq!(origin_requests.lock().unwrap().len(), 1);
    assert_eq!(proxy_requests.lock().unwrap().len(), 1);

    // An invalid proxy configuration fails explicitly and never silently goes direct.
    let invalid = ProxySettings::from_values(Some("ftp://127.0.0.1:21"), None, None)
        .expect_err("unsupported proxy scheme rejected");
    assert_eq!(invalid.kind(), ProxyConfigErrorKind::UnsupportedProxyScheme);
}
