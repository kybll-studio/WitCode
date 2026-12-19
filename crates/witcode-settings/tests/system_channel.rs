mod support;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use tempfile::tempdir;
use witcode_settings::channels::register_system_channel;
use witcode_settings::system::{
    GitBashDiscoveryOverrides, ServiceProbeParams, ServiceProbeResult, SystemService,
    SystemServiceOptions, TcpProbeParams,
};
use witcode_settings::ProxySettings;
use witcode_storage::paths::{
    current_platform_node_name, system_home_dir, WitcodeEnv, WitcodePaths,
};

fn system_service(options: SystemServiceOptions) -> Arc<SystemService> {
    Arc::new(SystemService::new(options))
}

#[tokio::test]
async fn system_info_and_shells_on_non_windows() {
    let dir = tempdir().unwrap();
    let env = WitcodeEnv::from_pairs([("ComSpec", "C:\\Windows\\system32\\cmd.exe")]);
    let mut options = SystemServiceOptions::new(env, "linux");
    options.git_bash_discovery = GitBashDiscoveryOverrides {
        is_executable: Some(Arc::new(|_| true)),
        ..GitBashDiscoveryOverrides::default()
    };
    let service = system_service(options);
    let harness = Harness::new(Duration::from_millis(100)).await;
    register_system_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("system");

    let info = to_json(&channel.call("info", args(vec![])).await.unwrap());
    assert_eq!(info["platform"], current_platform_node_name());
    let expected_home = system_home_dir().unwrap();
    assert_eq!(info["homedir"], expected_home.to_string_lossy().as_ref());

    // Non-win32 platforms return an empty shell list.
    let shells = to_json(
        &channel
            .call("listIntegratedTerminalShells", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(shells, json!([]));

    let error = channel
        .call("missingMethod", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Method not found: missingMethod");
    let _ = dir;
}

#[tokio::test]
async fn system_shells_on_windows_lists_cmd_and_git_bash() {
    // 1) No Git Bash found -> only CMD (ComSpec case-insensitive + trimmed).
    let env = WitcodeEnv::from_pairs([
        ("comspec", "  C:\\Windows\\system32\\cmd.exe  "),
        ("PATH", ""),
    ]);
    let mut options = SystemServiceOptions::new(env, "win32");
    options.git_bash_discovery = GitBashDiscoveryOverrides {
        is_executable: Some(Arc::new(|_| false)),
        read_registry_install_roots: Some(Arc::new(|| Box::pin(async { Ok(vec![]) }))),
        read_text_file: Some(Arc::new(|_| {
            Box::pin(async { Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")) })
        })),
        home_dir: Some(std::path::PathBuf::from("C:\\Users\\tester")),
    };
    let service = system_service(options);
    let shells = service.list_integrated_terminal_shells().await.unwrap();
    let shells = serde_json::to_value(&shells).unwrap();
    assert_eq!(
        shells,
        json!([{
            "dialect": "cmd",
            "id": "cmd:C:\\Windows\\system32\\cmd.exe",
            "label": "CMD",
            "path": "C:\\Windows\\system32\\cmd.exe",
            "source": "system"
        }])
    );

    // 2) Missing ComSpec -> cmd.exe fallback, plus fixed-path Git Bash hit.
    let env = WitcodeEnv::from_pairs([("PATH", "")]);
    let mut options = SystemServiceOptions::new(env, "win32");
    options.git_bash_discovery = GitBashDiscoveryOverrides {
        is_executable: Some(Arc::new(|path| {
            path.to_string_lossy()
                .eq_ignore_ascii_case("C:\\Program Files\\Git\\bin\\bash.exe")
        })),
        read_registry_install_roots: Some(Arc::new(|| Box::pin(async { Ok(vec![]) }))),
        read_text_file: Some(Arc::new(|_| {
            Box::pin(async { Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")) })
        })),
        home_dir: Some(std::path::PathBuf::from("C:\\Users\\tester")),
    };
    let service = system_service(options);
    let shells =
        serde_json::to_value(service.list_integrated_terminal_shells().await.unwrap()).unwrap();
    let shells = shells.as_array().unwrap();
    assert_eq!(shells.len(), 2);
    assert_eq!(shells[0]["id"], "cmd:cmd.exe");
    assert_eq!(shells[0]["path"], "cmd.exe");
    assert_eq!(
        shells[1],
        json!({
            "dialect": "git-bash",
            "id": "git-bash:C:\\Program Files\\Git\\bin\\bash.exe",
            "label": "Git Bash",
            "path": "C:\\Program Files\\Git\\bin\\bash.exe",
            "source": "system"
        })
    );

    // 3) PATH discovery with quoted entries, git.exe via PATHEXT and `dir/../bin/bash.exe`.
    let env = WitcodeEnv::from_pairs([
        ("ComSpec", "\"C:\\Windows\\System32\\cmd.exe\""),
        ("PATH", "\"C:\\Tools\\FakeGit\\cmd\";C:\\Other\\bin"),
        ("PATHEXT", ".EXE;.CMD"),
    ]);
    let mut options = SystemServiceOptions::new(env, "win32");
    options.git_bash_discovery = GitBashDiscoveryOverrides {
        is_executable: Some(Arc::new(|path| {
            let text = path.to_string_lossy().replace('/', "\\");
            text.eq_ignore_ascii_case("C:\\Tools\\FakeGit\\cmd\\git.exe")
                || text.eq_ignore_ascii_case("C:\\Tools\\FakeGit\\bin\\bash.exe")
        })),
        read_registry_install_roots: Some(Arc::new(|| Box::pin(async { Ok(vec![]) }))),
        read_text_file: Some(Arc::new(|_| {
            Box::pin(async { Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")) })
        })),
        home_dir: Some(std::path::PathBuf::from("C:\\Users\\tester")),
    };
    let service = system_service(options);
    let shells =
        serde_json::to_value(service.list_integrated_terminal_shells().await.unwrap()).unwrap();
    let shells = shells.as_array().unwrap();
    assert_eq!(shells.len(), 2);
    assert_eq!(shells[0]["path"], "C:\\Windows\\System32\\cmd.exe");
    assert_eq!(shells[1]["path"], "C:\\Tools\\FakeGit\\bin\\bash.exe");
    assert_eq!(shells[1]["source"], "path");

    // 4) ProgramFiles root (fromRoot requires bin/bash.exe, cmd/git.exe and git-bash.exe).
    let env = WitcodeEnv::from_pairs([("ProgramFiles", "D:\\Apps"), ("PATH", "")]);
    let mut options = SystemServiceOptions::new(env, "win32");
    options.git_bash_discovery = GitBashDiscoveryOverrides {
        is_executable: Some(Arc::new(|path| {
            let text = path
                .to_string_lossy()
                .to_ascii_lowercase()
                .replace('/', "\\");
            text.starts_with("d:\\apps\\git\\")
        })),
        read_registry_install_roots: Some(Arc::new(|| Box::pin(async { Ok(vec![]) }))),
        read_text_file: Some(Arc::new(|_| {
            Box::pin(async { Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")) })
        })),
        home_dir: Some(std::path::PathBuf::from("C:\\Users\\tester")),
    };
    let service = system_service(options);
    let shells =
        serde_json::to_value(service.list_integrated_terminal_shells().await.unwrap()).unwrap();
    assert_eq!(shells[1]["path"], "D:\\Apps\\Git\\bin\\bash.exe");
    assert_eq!(shells[1]["source"], "system");

    // 5) Registry and Scoop discovery sources.
    let env = WitcodeEnv::from_pairs([
        ("USERPROFILE", "C:\\Users\\tester"),
        ("PATH", ""),
        ("SCOOP", "C:\\ScoopRoot"),
    ]);
    let mut options = SystemServiceOptions::new(env, "win32");
    options.git_bash_discovery = GitBashDiscoveryOverrides {
        is_executable: Some(Arc::new(|path| {
            let text = path
                .to_string_lossy()
                .to_ascii_lowercase()
                .replace('/', "\\");
            text.starts_with("c:\\scooproot\\apps\\git\\current\\")
        })),
        read_registry_install_roots: Some(Arc::new(|| Box::pin(async { Ok(vec![]) }))),
        read_text_file: Some(Arc::new(|_| {
            Box::pin(async { Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")) })
        })),
        home_dir: Some(std::path::PathBuf::from("C:\\Users\\tester")),
    };
    let service = system_service(options);
    let shells =
        serde_json::to_value(service.list_integrated_terminal_shells().await.unwrap()).unwrap();
    assert_eq!(
        shells[1]["path"],
        "C:\\ScoopRoot\\apps\\git\\current\\bin\\bash.exe"
    );

    let env = WitcodeEnv::from_pairs([("PATH", "")]);
    let mut options = SystemServiceOptions::new(env, "win32");
    options.git_bash_discovery = GitBashDiscoveryOverrides {
        is_executable: Some(Arc::new(|path| {
            let text = path
                .to_string_lossy()
                .to_ascii_lowercase()
                .replace('/', "\\");
            text.starts_with("e:\\registrygit\\")
        })),
        read_registry_install_roots: Some(Arc::new(|| {
            Box::pin(async { Ok(vec!["E:\\RegistryGit".to_string()]) })
        })),
        read_text_file: Some(Arc::new(|_| {
            Box::pin(async { Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")) })
        })),
        home_dir: Some(std::path::PathBuf::from("C:\\Users\\tester")),
    };
    let service = system_service(options);
    let shells =
        serde_json::to_value(service.list_integrated_terminal_shells().await.unwrap()).unwrap();
    assert_eq!(shells[1]["path"], "E:\\RegistryGit\\bin\\bash.exe");
}

#[derive(Default)]
struct ProbeRecorder {
    tcp_calls: Vec<TcpProbeParams>,
    service_calls: Vec<ServiceProbeParams>,
}

fn scripted_service(
    tcp_outcomes: Vec<Result<i64, String>>,
    service_outcomes: Vec<Result<ServiceProbeResult, String>>,
    now: i64,
) -> (Arc<SystemService>, Arc<Mutex<ProbeRecorder>>) {
    let recorder = Arc::new(Mutex::new(ProbeRecorder::default()));
    let tcp_queue = Arc::new(Mutex::new(VecDeque::from(tcp_outcomes)));
    let service_queue = Arc::new(Mutex::new(VecDeque::from(service_outcomes)));
    let recorder_for_tcp = Arc::clone(&recorder);
    let recorder_for_service = Arc::clone(&recorder);
    let mut options = SystemServiceOptions::new(WitcodeEnv::default(), "linux");
    options.tcp_probe = Some(Arc::new(move |params: TcpProbeParams| {
        recorder_for_tcp.lock().unwrap().tcp_calls.push(params);
        let next = tcp_queue.lock().unwrap().pop_front();
        Box::pin(async move { next.unwrap_or_else(|| Err("no scripted tcp outcome".to_string())) })
            as Pin<Box<dyn Future<Output = Result<i64, String>> + Send>>
    }));
    options.service_probe = Some(Arc::new(move |params: ServiceProbeParams| {
        recorder_for_service
            .lock()
            .unwrap()
            .service_calls
            .push(params);
        let next = service_queue.lock().unwrap().pop_front();
        Box::pin(
            async move { next.unwrap_or_else(|| Err("no scripted service outcome".to_string())) },
        ) as Pin<Box<dyn Future<Output = Result<ServiceProbeResult, String>> + Send>>
    }));
    options.now_ms = Some(Arc::new(move || now));
    (system_service(options), recorder)
}

#[tokio::test]
async fn probe_intranet_tcp_service_mixed_and_normalization() {
    // 1) TCP-only with retry: first target succeeds on attempt 2, second fails all attempts.
    let (service, recorder) = scripted_service(
        vec![
            Err("connection refused".to_string()),
            Ok(17),
            Err("timeout(800ms)".to_string()),
            Err("connection refused".to_string()),
            Err("connection refused".to_string()),
            Err("connection refused".to_string()),
        ],
        vec![],
        1_700_000_000_000,
    );
    let harness = Harness::new(Duration::from_millis(100)).await;
    register_system_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("system");
    let request = json!({
        "targets": [
            { "host": " 10.0.0.1 ", "port": 22 },
            { "id": "  ", "kind": "tcp", "host": "10.0.0.2", "port": 70000, "timeoutMs": 10 },
            { "host": "   ", "port": 22 },
            { "host": "10.0.0.3", "port": 0, "id": "explicit-id" }
        ],
        "attempts": 2
    });
    let result = to_json(
        &channel
            .call("probeIntranet", args(vec![request]))
            .await
            .unwrap(),
    );
    assert_eq!(result["isIntranet"], true);
    assert_eq!(result["reachedTargetCount"], 1);
    assert_eq!(result["requiredSuccessCount"], 1);
    assert_eq!(result["totalTargets"], 3);
    assert_eq!(result["checkedAt"].as_f64(), Some(1_700_000_000_000.0));
    assert_eq!(result["strategy"], "tcp-connect");
    let results = result["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(
        results[0],
        json!({
            "targetId": "10.0.0.1:22",
            "kind": "tcp",
            "host": "10.0.0.1",
            "port": 22,
            "reachable": true,
            "attemptCount": 2,
            "latencyMs": 17
        })
    );
    assert_eq!(
        results[1],
        json!({
            "targetId": "10.0.0.2:22",
            "kind": "tcp",
            "host": "10.0.0.2",
            "port": 22,
            "reachable": false,
            "attemptCount": 2,
            "latencyMs": null,
            "error": "connection refused"
        })
    );
    assert_eq!(
        results[2],
        json!({
            "targetId": "explicit-id",
            "kind": "tcp",
            "host": "10.0.0.3",
            "port": 22,
            "reachable": false,
            "attemptCount": 2,
            "latencyMs": null,
            "error": "connection refused"
        })
    );
    let calls = recorder.lock().unwrap().tcp_calls.clone();
    assert_eq!(calls.len(), 6);
    assert_eq!(
        calls[0],
        TcpProbeParams {
            host: "10.0.0.1".to_string(),
            port: 22,
            timeout_ms: 800
        }
    );
    assert_eq!(calls[2].timeout_ms, 100, "timeout clamped to minimum 100ms");
    assert_eq!(calls[3].timeout_ms, 100, "timeout clamped to minimum 100ms");
    assert_eq!(calls[4].port, 22, "invalid port falls back to 22");
    assert_eq!(calls[4].host, "10.0.0.3");

    // 2) Service-only with expected marker, token header param and retries.
    let (service2, recorder2) = scripted_service(
        vec![],
        vec![
            Err("HTTP 503".to_string()),
            Ok(ServiceProbeResult {
                latency_ms: 12,
                marker: Some("wrong".to_string()),
            }),
            Ok(ServiceProbeResult {
                latency_ms: 9,
                marker: Some("right".to_string()),
            }),
            Ok(ServiceProbeResult {
                latency_ms: 5,
                marker: None,
            }),
        ],
        42,
    );
    let harness2 = Harness::new(Duration::from_millis(100)).await;
    register_system_channel(&harness2.server, Arc::clone(&service2));
    let channel2 = harness2.client.get_channel("system");
    let recorder = recorder2;
    let request = json!({
        "targets": [
            { "kind": "service", "url": " http://10.0.0.9:3850/probe ", "expectedMarker": " right ", "token": " secret-token " },
            { "kind": "service", "url": "http://10.0.0.8/probe" },
            { "kind": "service", "url": "ftp://ignored.example/x" },
            { "kind": "service", "url": "   " },
            { "kind": "service", "url": "not a url" }
        ],
        "attempts": 3,
        "requiredSuccessCount": 2
    });
    let result = to_json(
        &channel2
            .call("probeIntranet", args(vec![request]))
            .await
            .unwrap(),
    );
    assert_eq!(result["strategy"], "service-http");
    assert_eq!(result["totalTargets"], 2);
    assert_eq!(result["reachedTargetCount"], 2);
    assert_eq!(result["requiredSuccessCount"], 2);
    assert_eq!(result["isIntranet"], true);
    let results = result["results"].as_array().unwrap();
    assert_eq!(
        results[0],
        json!({
            "targetId": "http://10.0.0.9:3850/probe",
            "kind": "service",
            "url": "http://10.0.0.9:3850/probe",
            "reachable": true,
            "attemptCount": 3,
            "latencyMs": 9,
            "marker": "right"
        })
    );
    // marker omitted when absent.
    assert_eq!(
        results[1],
        json!({
            "targetId": "http://10.0.0.8/probe",
            "kind": "service",
            "url": "http://10.0.0.8/probe",
            "reachable": true,
            "attemptCount": 1,
            "latencyMs": 5
        })
    );
    let calls = recorder.lock().unwrap().service_calls.clone();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls[0],
        ServiceProbeParams {
            url: "http://10.0.0.9:3850/probe".to_string(),
            timeout_ms: 800,
            token: Some("secret-token".to_string()),
        }
    );
    assert_eq!(calls[3].token, None);
    // The token is never echoed in results.
    assert!(!result.to_string().contains("secret-token"));

    // 3) Marker mismatch error + ok=false error + empty targets.
    // Scripted probe futures resolve immediately, so each target consumes its own
    // retries back-to-back in target order: a1, a2, b1, b2, c1, c2.
    let (service, _) = scripted_service(
        vec![],
        vec![
            Ok(ServiceProbeResult {
                latency_ms: 1,
                marker: None,
            }),
            Ok(ServiceProbeResult {
                latency_ms: 1,
                marker: None,
            }),
            Ok(ServiceProbeResult {
                latency_ms: 1,
                marker: Some("other".to_string()),
            }),
            Err("service returned ok=false".to_string()),
            Err("timeout(800ms)".to_string()),
            Err("timeout(800ms)".to_string()),
        ],
        7,
    );
    let result = serde_json::to_value(
        service
            .probe_intranet(&json!({
                "targets": [
                    { "kind": "service", "url": "http://a/probe", "expectedMarker": "m", "id": "a" },
                    { "kind": "service", "url": "http://b/probe", "expectedMarker": "m", "id": "b" },
                    { "kind": "service", "url": "http://c/probe", "id": "c" }
                ],
                "attempts": 2
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["isIntranet"], false);
    let results = result["results"].as_array().unwrap();
    assert_eq!(
        results[0]["error"],
        "marker mismatch(expected=m, actual=<empty>)"
    );
    assert_eq!(results[0]["attemptCount"], 2);
    assert_eq!(results[1]["error"], "service returned ok=false");
    assert_eq!(results[1]["attemptCount"], 2);
    assert_eq!(results[2]["error"], "timeout(800ms)");
    assert_eq!(results[2]["attemptCount"], 2);
    assert_eq!(results[0]["reachable"], false);
    assert_eq!(results[0]["latencyMs"], Json::Null);
    // Marker mismatch message with an actual marker value.
    let (service, _) = scripted_service(
        vec![],
        vec![Ok(ServiceProbeResult {
            latency_ms: 1,
            marker: Some("other".to_string()),
        })],
        7,
    );
    let mismatch = serde_json::to_value(
        service
            .probe_intranet(&json!({
                "targets": [
                    { "kind": "service", "url": "http://b/probe", "expectedMarker": "m", "id": "b" }
                ],
                "attempts": 1
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        mismatch["results"][0]["error"],
        "marker mismatch(expected=m, actual=other)"
    );

    let (service, _) = scripted_service(vec![], vec![], 9);
    let empty = serde_json::to_value(
        service
            .probe_intranet(&json!({ "targets": [] }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(empty["isIntranet"], false);
    assert_eq!(empty["totalTargets"], 0);
    assert_eq!(empty["requiredSuccessCount"], 1);
    assert_eq!(empty["reachedTargetCount"], 0);
    assert_eq!(empty["strategy"], "tcp-connect");
    assert_eq!(empty["results"], json!([]));

    // 4) Mixed strategy, attempts clamp and requiredSuccessCount clamp.
    let (service, recorder) = scripted_service(
        vec![Ok(3), Ok(4)],
        vec![Ok(ServiceProbeResult {
            latency_ms: 8,
            marker: None,
        })],
        100,
    );
    let result = serde_json::to_value(
        service
            .probe_intranet(&json!({
                "targets": [
                    { "host": "10.0.0.1" },
                    { "kind": "service", "url": "http://10.0.0.1/probe" }
                ],
                "attempts": 99,
                "requiredSuccessCount": 99
            }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["strategy"], "mixed");
    assert_eq!(result["requiredSuccessCount"], 2);
    assert_eq!(result["isIntranet"], true);
    assert_eq!(recorder.lock().unwrap().tcp_calls.len(), 1);

    // 5) Missing/invalid request errors.
    let error = service.probe_intranet(&json!({})).await.unwrap_err();
    assert!(error.message().contains("targets"));
    let error = service
        .probe_intranet(&json!({ "targets": "nope" }))
        .await
        .unwrap_err();
    assert!(error.message().contains("targets must be an array"));
    let error = service.probe_intranet(&json!(null)).await.unwrap_err();
    assert!(error.message().contains("expected object"));
}

#[tokio::test]
async fn probe_intranet_real_tcp_and_http() {
    // Real TCP listener.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            drop(stream);
        }
    });
    // Pick a port that is bound then released (connection refused).
    let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    let service = system_service(SystemServiceOptions::new(WitcodeEnv::default(), "linux"));
    let result = service
        .probe_intranet(&json!({
            "targets": [
                { "id": "open", "host": "127.0.0.1", "port": port, "timeoutMs": 1000 },
                { "id": "closed", "host": "127.0.0.1", "port": closed_port, "timeoutMs": 300 }
            ],
            "attempts": 1
        }))
        .await
        .unwrap();
    let results = serde_json::to_value(&result).unwrap();
    let results = results["results"].as_array().unwrap();
    assert_eq!(
        results[0]["reachable"], true,
        "open port reachable: {results:?}"
    );
    assert_eq!(
        results[1]["reachable"], false,
        "closed port unreachable: {results:?}"
    );
    assert!(results[1]["error"].as_str().is_some());
    assert_eq!(result.strategy, "tcp-connect");
    assert!(result.is_intranet);

    // Real HTTP probe service.
    let app = axum_stub::router();
    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum_stub::serve(http_listener, app).await;
    });
    let base = format!("http://127.0.0.1:{http_port}");
    let result = service
        .probe_intranet(&json!({
            "targets": [
                { "id": "ok", "kind": "service", "url": format!("{base}/probe"), "expectedMarker": "hello", "token": "tok-123" },
                { "id": "not-ok", "kind": "service", "url": format!("{base}/not-ok"), "attempts": 1 },
                { "id": "missing", "kind": "service", "url": format!("{base}/missing") }
            ],
            "attempts": 1
        }))
        .await
        .unwrap();
    let results = serde_json::to_value(&result).unwrap();
    let results = results["results"].as_array().unwrap();
    assert_eq!(results[0]["reachable"], true, "ok probe: {results:?}");
    assert_eq!(results[0]["marker"], "hello");
    assert_eq!(results[1]["reachable"], false);
    assert_eq!(results[1]["error"], "service returned ok=false");
    assert_eq!(results[2]["reachable"], false);
    assert_eq!(results[2]["error"], "HTTP 404");
    assert_eq!(result.strategy, "service-http");
    assert_eq!(result.reached_target_count, 1);
}

/// Minimal forward HTTP proxy stub: records the absolute request line/headers
/// and answers every request with a JSON probe response.
mod proxy_stub {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub async fn start(marker: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_for_task = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen_for_task);
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 8192];
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    seen.lock().unwrap().push(request);
                    let body = format!(r#"{{"ok":true,"marker":"{marker}"}}"#);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), seen)
    }
}

#[tokio::test]
async fn probe_intranet_service_uses_proxy_settings() {
    // 1) Non-loopback service targets go through the configured httpProxy.
    let (proxy_url, seen) = proxy_stub::start("via-proxy").await;
    let mut options = SystemServiceOptions::new(WitcodeEnv::default(), "linux");
    options.proxy_settings = Some(Ok(
        ProxySettings::from_values(Some(&proxy_url), None, None).unwrap()
    ));
    let service = system_service(options);
    let result = service
        .probe_intranet(&json!({
            "targets": [{
                "id": "proxied",
                "kind": "service",
                "url": "http://search.example.invalid:3850/probe",
                "expectedMarker": "via-proxy",
                "token": "t-1"
            }],
            "attempts": 1
        }))
        .await
        .unwrap();
    assert!(result.is_intranet, "probe through proxy should succeed");
    let requests = seen.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        1,
        "proxy should receive exactly one request"
    );
    assert!(
        requests[0].starts_with("GET http://search.example.invalid:3850/probe HTTP/1.1"),
        "proxy request line: {}",
        requests[0]
    );
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("x-witcode-intranet-token: t-1"),
        "proxy request headers: {}",
        requests[0]
    );
    let results = serde_json::to_value(&result).unwrap();
    assert_eq!(results["results"][0]["marker"], json!("via-proxy"));

    // 2) Invalid proxy settings fail closed before any request is attempted.
    let bad_proxy = ProxySettings::from_values(Some("ftp://127.0.0.1:21"), None, None)
        .expect_err("unsupported proxy scheme");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accepted_task = Arc::clone(&accepted);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            accepted_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(stream);
        }
    });
    let mut invalid_options = SystemServiceOptions::new(WitcodeEnv::default(), "linux");
    invalid_options.proxy_settings = Some(Err(bad_proxy));
    let invalid_service = system_service(invalid_options);
    let invalid_result = invalid_service
        .probe_intranet(&json!({
            "targets": [{
                "id": "bad",
                "kind": "service",
                "url": format!("http://127.0.0.1:{local_port}/probe"),
                "timeoutMs": 200
            }],
            "attempts": 1
        }))
        .await
        .unwrap();
    let invalid_results = serde_json::to_value(&invalid_result).unwrap();
    assert_eq!(invalid_results["isIntranet"], false);
    let error = invalid_results["results"][0]["error"]
        .as_str()
        .expect("fail-closed error");
    assert!(
        error.contains("proxy configuration error"),
        "expected proxy config error, got {error}"
    );
    assert_eq!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "invalid proxy config must not fall back to a direct connection"
    );
}

#[tokio::test]
async fn probe_intranet_service_respects_loopback_and_no_proxy() {
    // Loopback targets never go through the proxy even when httpProxy is set.
    let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_port = local_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum_stub::serve(local_listener, axum_stub::router()).await;
    });
    let (proxy_url, seen) = proxy_stub::start("should-not-be-used").await;
    let mut options = SystemServiceOptions::new(WitcodeEnv::default(), "linux");
    options.proxy_settings = Some(Ok(
        ProxySettings::from_values(Some(&proxy_url), None, None).unwrap()
    ));
    let service = system_service(options);
    let loopback = service
        .probe_intranet(&json!({
            "targets": [{
                "id": "local",
                "kind": "service",
                "url": format!("http://127.0.0.1:{local_port}/probe"),
                "expectedMarker": "hello",
                "token": "tok-123"
            }],
            "attempts": 1
        }))
        .await
        .unwrap();
    assert!(
        loopback.is_intranet,
        "loopback probe should connect directly"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "loopback probe must bypass httpProxy"
    );

    // IPv4-mapped IPv6 loopback is normalized like `canonical_ip` and stays direct.
    // Some Windows hosts disable IPv4-mapped IPv6 loopback at the OS level; only
    // require a successful direct connect when the host itself supports it, but
    // always require that the configured proxy receives zero traffic.
    let mapped_addr: std::net::SocketAddr =
        format!("[::ffff:127.0.0.1]:{local_port}").parse().unwrap();
    let mapped_direct_supported = tokio::net::TcpStream::connect(mapped_addr).await.is_ok();
    let mapped_loopback = service
        .probe_intranet(&json!({
            "targets": [{
                "id": "local-mapped",
                "kind": "service",
                "url": format!("http://[::ffff:127.0.0.1]:{local_port}/probe"),
                "expectedMarker": "hello",
                "token": "tok-123"
            }],
            "attempts": 1
        }))
        .await
        .unwrap();
    let mapped_results = serde_json::to_value(&mapped_loopback).unwrap();
    assert!(
        seen.lock().unwrap().is_empty(),
        "IPv4-mapped loopback probe must bypass httpProxy"
    );
    if mapped_direct_supported {
        assert!(
            mapped_loopback.is_intranet,
            "IPv4-mapped loopback probe should connect directly: {mapped_results}"
        );
    } else {
        assert_eq!(mapped_results["results"][0]["reachable"], false);
        assert!(
            mapped_results["results"][0]["error"].as_str().is_some(),
            "unsupported mapped loopback should report a direct connection error: {mapped_results}"
        );
    }

    // no_proxy matches bypass the proxy as well (direct attempt fails for
    // the reserved .invalid host and the proxy sees no traffic).
    let (proxy_url2, seen2) = proxy_stub::start("via-proxy").await;
    let mut options2 = SystemServiceOptions::new(WitcodeEnv::default(), "linux");
    options2.proxy_settings = Some(Ok(ProxySettings::from_values(
        Some(&proxy_url2),
        Some("bypass.example.invalid, 10.0.0.0/8"),
        None,
    )
    .unwrap()));
    let service2 = system_service(options2);
    let bypass = service2
        .probe_intranet(&json!({
            "targets": [{
                "id": "bypass",
                "kind": "service",
                "url": "http://bypass.example.invalid:9/probe",
                "timeoutMs": 300
            }],
            "attempts": 1
        }))
        .await
        .unwrap();
    assert!(!bypass.is_intranet);
    assert!(
        seen2.lock().unwrap().is_empty(),
        "no_proxy target must not reach the proxy"
    );
}

#[tokio::test]
async fn probe_intranet_service_loads_proxy_from_paths_setting_file() {
    let dir = tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let (proxy_url, seen) = proxy_stub::start("from-setting").await;
    let setting_file = paths.setting_file();
    std::fs::create_dir_all(setting_file.parent().unwrap()).unwrap();
    std::fs::write(
        &setting_file,
        serde_json::to_vec(&json!({ "httpProxy": proxy_url })).unwrap(),
    )
    .unwrap();
    let options = SystemServiceOptions::from_paths(&paths);
    let service = system_service(options);
    let result = service
        .probe_intranet(&json!({
            "targets": [{
                "id": "from-settings",
                "kind": "service",
                "url": "http://search.example.invalid:3850/probe",
                "expectedMarker": "from-setting"
            }],
            "attempts": 1
        }))
        .await
        .unwrap();
    assert!(result.is_intranet);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// Minimal HTTP/1.1 stub server using only tokio (avoids extra dev-dependencies).
mod axum_stub {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub struct App;

    pub fn router() -> App {
        App
    }

    pub async fn serve(listener: TcpListener, _app: App) -> std::io::Result<()> {
        let seen_token = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        loop {
            let (mut stream, _) = listener.accept().await?;
            let seen_token = Arc::clone(&seen_token);
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                let Ok(read) = stream.read(&mut buffer).await else {
                    return;
                };
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let mut lines = request.lines();
                let request_line = lines.next().unwrap_or_default();
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                let token = request
                    .lines()
                    .find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower
                            .strip_prefix("x-witcode-intranet-token:")
                            .map(|value| line[line.len() - value.len()..].trim().to_string())
                    })
                    .unwrap_or_default();
                seen_token.lock().await.push(token.clone());
                let (status, body) = match path {
                    "/probe" => {
                        if token == "tok-123" {
                            ("200 OK", r#"{"ok":true,"marker":"hello"}"#)
                        } else {
                            ("401 Unauthorized", r#"{"ok":false}"#)
                        }
                    }
                    "/not-ok" => ("200 OK", r#"{"ok":false}"#),
                    _ => ("404 Not Found", "{}"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    }
}
