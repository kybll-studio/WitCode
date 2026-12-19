//! T2b wiring coverage for the real preinstalled-tools installer runtime:
//! catalog lookup/envelopes, settings persistence through app `setting.json`, subscription
//! replay, strict command parsing, init-failure fallback and the shared Chrome extension
//! directory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use witcode_desktop_lib::platform::execute;
use witcode_desktop_lib::platform::preinstalled::{
    self, PreinstalledToolsRuntime, PreinstalledToolsRuntimeConfig,
};
use witcode_desktop_lib::platform::PlatformManager;
use witcode_preinstalled::{
    CancellationToken, DownloadFuture, DownloadOptions, DownloadTransport, PreinstalledError,
    PreinstalledToolsCommand, PreinstalledToolsPaths, PreinstalledToolsRelease,
};

static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "witcode-preinstalled-wiring-{label}-{}-{id}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
struct RecordingTransport {
    calls: AtomicUsize,
}

impl DownloadTransport for RecordingTransport {
    fn download<'a>(
        &'a self,
        _url: &'a str,
        _destination: &'a Path,
        _options: &'a DownloadOptions,
        _cancel: &'a CancellationToken,
        _progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> DownloadFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(PreinstalledError::network("test transport disabled")) })
    }
}

fn never_transport() -> Arc<dyn DownloadTransport> {
    Arc::new(RecordingTransport::default())
}

fn platform_token() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn arch_token() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x64"
    } else {
        "arm64"
    }
}

fn catalog_entry(tool_id: &str) -> Value {
    json!({
        "toolId": tool_id,
        "displayName": format!("Tool {tool_id}"),
        "resources": [{
            "toolId": tool_id,
            "resourceId": format!("{tool_id}-1.0.0"),
            "version": "1.0.0",
            "platforms": [{ "platform": platform_token(), "arch": arch_token() }],
            "binaryArch": arch_token(),
            "installedSizeBytes": 1024,
            "requiredFiles": ["bin/tool"],
            "entries": [{ "name": "tool", "target": "bin/tool", "args": [], "env": [] }],
            "runtimeChecks": [{
                "entry": "tool",
                "args": [],
                "expectedOutput": "ok",
                "timeoutMs": 1000
            }],
            "archive": {
                "format": "tar.gz",
                "sizeBytes": 256,
                "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "path": format!("archives/{tool_id}.tar.gz")
            }
        }]
    })
}

fn write_catalog(path: &Path, tool_id: &str) {
    write_catalog_value(path, &json!([catalog_entry(tool_id)]));
}

fn write_catalog_value(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create catalog dir");
    }
    std::fs::write(
        path,
        serde_json::to_vec_pretty(value).expect("serialize catalog"),
    )
    .expect("write catalog");
}

fn base_config(root: &TempDir) -> PreinstalledToolsRuntimeConfig {
    let mut config =
        PreinstalledToolsRuntimeConfig::new(root.path().join("data"), root.path().join("config"));
    config.release = PreinstalledToolsRelease::Production;
    config.transport = Some(never_transport());
    config.auto_prepare = false;
    config
}

fn create_installed_tool(
    data_root: &Path,
    release: PreinstalledToolsRelease,
    tool_id: &str,
) -> PathBuf {
    let paths = PreinstalledToolsPaths::resolve(data_root, release).expect("resolve paths");
    let tool_paths = paths.tool(tool_id).expect("tool paths");
    let version_dir = tool_paths.versions_dir.join(format!("{tool_id}-1.0.0"));
    let bin_dir = version_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create installed bin dir");
    std::fs::write(bin_dir.join("tool"), b"#!/bin/sh\necho ok\n").expect("write tool file");
    let record = json!({
        "schemaVersion": 1,
        "toolId": tool_id,
        "resourceId": format!("{tool_id}-1.0.0"),
        "version": "1.0.0",
        "platform": platform_token(),
        "arch": arch_token(),
        "installationDir": version_dir.to_string_lossy(),
        "installedSizeBytes": 16,
        "requiredFiles": ["bin/tool"],
        "entries": [{ "name": "tool", "target": "bin/tool", "args": [], "env": [] }],
        "installedAt": "2026-01-01T00:00:00Z"
    });
    std::fs::write(
        &tool_paths.record_path,
        serde_json::to_vec_pretty(&record).expect("serialize record"),
    )
    .expect("write record");
    tool_paths.record_path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_without_catalog_reports_available_empty_snapshot_and_explicit_command_errors() {
    let root = TempDir::new("no-catalog");
    let manager = PlatformManager::new();
    let runtime = manager.preinstalled_runtime();
    // Before initialization the subscription replay is the honest unavailable fallback.
    let before = witcode_desktop_lib::platform::subscription_initial_payloads_for(
        &manager,
        "onPreinstalledToolsState",
    );
    assert_eq!(before, vec![preinstalled::state_snapshot()]);

    let installer = runtime
        .start(base_config(&root))
        .await
        .expect("start runtime");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    assert_eq!(snapshot["tools"], json!([]));
    assert_eq!(snapshot["autoInstallEnabled"], json!(false));
    assert!(snapshot.get("unavailableReason").is_none());
    let text = snapshot.to_string();
    assert!(!text.contains('\\') && !text.contains('/'), "{text}");

    // Subscription initial replay returns the live runtime snapshot.
    let replay = witcode_desktop_lib::platform::subscription_initial_payloads_for(
        &manager,
        "onPreinstalledToolsState",
    );
    assert_eq!(replay, vec![snapshot]);

    // Unknown tool command error is explicit, bounded and path-free.
    let command =
        preinstalled::parse_command(&json!({ "type": "prepare", "toolId": "ripgrep" })).unwrap();
    let error = preinstalled::execute_command(&runtime, command)
        .await
        .expect_err("unknown tool must fail");
    assert!(error.contains("(runtime)"), "{error}");
    assert!(error.contains("unknown tool id"), "{error}");
    assert!(!error.chars().any(char::is_control), "{error}");
    assert!(!error.contains('\\') && !error.contains('/'), "{error}");
    assert!(error.len() < 400, "error was not bounded: {}", error.len());

    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_or_invalid_catalog_keeps_manifest_none_and_preserves_installed_tools() {
    let root = TempDir::new("preserve");
    let config = base_config(&root);
    let record_path = create_installed_tool(&config.data_root, config.release, "tool-a");
    let version_file = record_path
        .parent()
        .unwrap()
        .join("versions")
        .join("tool-a-1.0.0")
        .join("bin")
        .join("tool");
    assert!(version_file.exists());

    // Missing catalog: manifest None, runtime available, installed files preserved.
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start missing catalog");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    assert_eq!(snapshot["tools"], json!([]));
    assert!(record_path.exists());
    assert!(version_file.exists());
    installer.dispose().await.expect("dispose");

    // Corrupt JSON catalog: manifest None, installed files preserved.
    std::fs::write(&config.catalog_app_path, b"not json").expect("write corrupt catalog");
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start corrupt catalog");
    assert_eq!(runtime.snapshot()["runtimeAvailable"], json!(true));
    assert_eq!(runtime.snapshot()["tools"], json!([]));
    assert!(record_path.exists());
    installer.dispose().await.expect("dispose");

    // Invalid catalog schema: manifest None, installed files preserved.
    std::fs::write(&config.catalog_app_path, br#"[{"toolId":"Bad_ID"}]"#)
        .expect("write invalid catalog");
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start invalid catalog");
    assert_eq!(runtime.snapshot()["runtimeAvailable"], json!(true));
    assert_eq!(runtime.snapshot()["tools"], json!([]));
    assert!(record_path.exists());
    installer.dispose().await.expect("dispose");

    // Envelope with valid catalog entry but invalid base URLs: catalog resolves (Some),
    // tools remain listed with null targets and installed files are not treated as unlisted.
    let envelope = json!({
        "downloadBaseUrls": ["ftp://invalid"],
        "catalog": [catalog_entry("tool-a")]
    });
    write_catalog_value(&config.catalog_app_path, &envelope);
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start invalid base urls");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    assert_eq!(snapshot["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(snapshot["tools"][0]["toolId"], json!("tool-a"));
    assert_eq!(snapshot["tools"][0]["target"], Value::Null);
    assert!(snapshot["tools"][0]["installed"].is_object());
    assert!(record_path.exists());
    assert!(version_file.exists());
    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_lookup_order_is_env_override_then_app_data_then_resource() {
    let root = TempDir::new("lookup");
    let mut config = base_config(&root);
    let env_catalog = root.path().join("env-catalog.json");
    let resource_catalog = root
        .path()
        .join("resource")
        .join("preinstalled-tools")
        .join("catalog.json");
    write_catalog(&env_catalog, "tool-env");
    write_catalog(&config.catalog_app_path, "tool-app");
    write_catalog(&resource_catalog, "tool-res");
    config.catalog_env_path = Some(env_catalog);
    config.catalog_resource_path = Some(resource_catalog);
    // A catalog array alone has no download base URLs; provide a valid base so entries
    // resolve to targets (otherwise the core keeps tools with manifest: null by contract).
    config.download_base_urls_env = Some("https://downloads.example.test/base/".to_owned());

    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start env catalog");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    assert_eq!(snapshot["tools"][0]["toolId"], json!("tool-env"));
    assert_eq!(
        snapshot["tools"][0]["target"]["resourceId"],
        json!("tool-env-1.0.0")
    );
    assert_eq!(snapshot["tools"][0]["status"], json!("not-installed"));
    assert!(!snapshot.to_string().contains("http"), "{snapshot}");
    installer.dispose().await.expect("dispose");

    // Env override unset: app_data catalog wins over the resource catalog.
    config.catalog_env_path = None;
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start app catalog");
    assert_eq!(runtime.snapshot()["tools"][0]["toolId"], json!("tool-app"));
    installer.dispose().await.expect("dispose");

    // App catalog missing: resource catalog is used.
    std::fs::remove_file(&config.catalog_app_path).expect("remove app catalog");
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start resource catalog");
    assert_eq!(runtime.snapshot()["tools"][0]["toolId"], json!("tool-res"));
    installer.dispose().await.expect("dispose");

    // Explicit env override pointing at a missing file is authoritative (no silent fallback).
    config.catalog_env_path = Some(root.path().join("missing-env-catalog.json"));
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start missing override");
    assert_eq!(runtime.snapshot()["tools"], json!([]));
    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_envelope_and_env_download_base_urls_resolve_targets() {
    let root = TempDir::new("envelope");
    let mut config = base_config(&root);
    let envelope = json!({
        "downloadBaseUrls": ["https://downloads.example.test/base/"],
        "catalog": [catalog_entry("tool-a")]
    });
    write_catalog_value(&config.catalog_app_path, &envelope);
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime.start(config.clone()).await.expect("start envelope");
    assert_eq!(
        runtime.snapshot()["tools"][0]["target"]["resourceId"],
        json!("tool-a-1.0.0")
    );
    installer.dispose().await.expect("dispose");

    // Environment base URLs override invalid envelope bases.
    let invalid_envelope = json!({
        "downloadBaseUrls": ["ftp://bad"],
        "catalog": [catalog_entry("tool-a")]
    });
    write_catalog_value(&config.catalog_app_path, &invalid_envelope);
    config.download_base_urls_env =
        Some("https://one.example.test/a, https://two.example.test/b".to_owned());
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start env bases");
    assert_eq!(
        runtime.snapshot()["tools"][0]["target"]["resourceId"],
        json!("tool-a-1.0.0")
    );
    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_auto_install_and_agent_toggle_persist_to_app_setting_json_and_survive_restart() {
    let root = TempDir::new("settings");
    let config = base_config(&root);
    std::fs::create_dir_all(&config.config_dir).expect("create config dir");
    let setting_path = config.config_dir.join("setting.json");
    std::fs::write(
        &setting_path,
        serde_json::to_vec_pretty(&json!({
            "localePreference": "zh-CN",
            "unrelated": { "keep": true }
        }))
        .unwrap(),
    )
    .expect("seed setting.json");
    write_catalog(&config.catalog_app_path, "tool-a");

    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime.start(config.clone()).await.expect("start runtime");
    assert_eq!(runtime.snapshot()["autoInstallEnabled"], json!(false));
    assert_eq!(runtime.snapshot()["tools"][0]["agentEnabled"], json!(true));

    let set_auto =
        preinstalled::parse_command(&json!({ "type": "set-auto-install", "enabled": true }))
            .unwrap();
    let snapshot = preinstalled::execute_command(&runtime, set_auto)
        .await
        .expect("set auto install");
    assert_eq!(snapshot["autoInstallEnabled"], json!(true));
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(&setting_path).unwrap()).unwrap();
    assert_eq!(stored["preinstalledToolsAutoInstall"], json!(true));
    assert_eq!(stored["localePreference"], json!("zh-CN"));
    assert_eq!(stored["unrelated"]["keep"], json!(true));

    let disable_agent = preinstalled::parse_command(
        &json!({ "type": "set-agent-enabled", "toolId": "tool-a", "enabled": false }),
    )
    .unwrap();
    let snapshot = preinstalled::execute_command(&runtime, disable_agent)
        .await
        .expect("disable agent");
    assert_eq!(snapshot["tools"][0]["agentEnabled"], json!(false));
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(&setting_path).unwrap()).unwrap();
    assert_eq!(stored["preinstalledToolsAgentDisabled"], json!(["tool-a"]));
    assert_eq!(stored["preinstalledToolsAutoInstall"], json!(true));
    installer.dispose().await.expect("dispose");

    // Restart reads the same app setting.json values.
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("restart runtime");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    assert_eq!(snapshot["autoInstallEnabled"], json!(true));
    assert_eq!(snapshot["tools"][0]["toolId"], json!("tool-a"));
    assert_eq!(snapshot["tools"][0]["agentEnabled"], json!(false));
    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_auto_install_triggers_prepare_on_startup_when_enabled() {
    let root = TempDir::new("auto-start");
    let mut config = base_config(&root);
    std::fs::create_dir_all(&config.config_dir).expect("create config dir");
    std::fs::write(
        config.config_dir.join("setting.json"),
        br#"{"preinstalledToolsAutoInstall":true}"#,
    )
    .expect("seed setting.json");
    write_catalog(&config.catalog_app_path, "tool-a");
    let transport = Arc::new(RecordingTransport::default());
    config.transport = Some(Arc::clone(&transport) as Arc<dyn DownloadTransport>);
    config.download_base_urls_env = Some("https://downloads.example.test/base/".to_owned());
    config.auto_prepare = true;
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime.start(config).await.expect("start runtime");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while transport.calls.load(Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "saved auto install did not trigger a prepare"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(runtime.snapshot()["autoInstallEnabled"], json!(true));
    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupt_setting_json_falls_back_closed_and_blocks_overwrite() {
    let root = TempDir::new("corrupt-settings");
    let config = base_config(&root);
    std::fs::create_dir_all(&config.config_dir).expect("create config dir");
    let setting_path = config.config_dir.join("setting.json");
    std::fs::write(&setting_path, b"{ not valid json").expect("write corrupt setting.json");
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime.start(config.clone()).await.expect("start runtime");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    assert_eq!(snapshot["autoInstallEnabled"], json!(false));
    assert_eq!(std::fs::read(&setting_path).unwrap(), b"{ not valid json");
    let command =
        preinstalled::parse_command(&json!({ "type": "set-auto-install", "enabled": true }))
            .unwrap();
    let error = preinstalled::execute_command(&runtime, command)
        .await
        .expect_err("corrupt settings must fail closed");
    assert!(error.contains("(runtime)"), "{error}");
    assert!(!error.chars().any(char::is_control), "{error}");
    assert!(!error.contains('\\') && !error.contains('/'), "{error}");
    assert_eq!(std::fs::read(&setting_path).unwrap(), b"{ not valid json");
    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_setting_errors_start_with_defaults_and_explicit_command_repairs_both_keys() {
    let root = TempDir::new("typed-settings");
    let config = base_config(&root);
    std::fs::create_dir_all(&config.config_dir).expect("create config dir");
    let setting_path = config.config_dir.join("setting.json");

    // Both typed-invalid shapes (string instead of bool / non-array and non-string entry) fail
    // closed at startup without rewriting the file.
    for invalid_agent_disabled in [json!("x"), json!(["tool-a", 7])] {
        let original = serde_json::to_vec_pretty(&json!({
            "localePreference": "zh-CN",
            "unrelated": { "keep": true },
            "preinstalledToolsAutoInstall": "yes",
            "preinstalledToolsAgentDisabled": invalid_agent_disabled
        }))
        .unwrap();
        std::fs::write(&setting_path, &original).expect("seed typed setting.json");
        let runtime = Arc::new(PreinstalledToolsRuntime::new());
        let installer = runtime.start(config.clone()).await.expect("start runtime");
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot["runtimeAvailable"], json!(true));
        assert_eq!(snapshot["autoInstallEnabled"], json!(false));
        assert_eq!(snapshot["tools"], json!([]));
        assert_eq!(
            std::fs::read(&setting_path).unwrap(),
            original,
            "startup must not rewrite typed-invalid settings"
        );
        installer.dispose().await.expect("dispose");
    }

    // An explicit command succeeds, repairs both keys (core passes both to SettingsStore::save)
    // and preserves unrelated keys.
    std::fs::write(
        &setting_path,
        serde_json::to_vec_pretty(&json!({
            "localePreference": "zh-CN",
            "unrelated": { "keep": true },
            "preinstalledToolsAutoInstall": "yes",
            "preinstalledToolsAgentDisabled": "x"
        }))
        .unwrap(),
    )
    .expect("seed typed setting.json for repair");
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime.start(config.clone()).await.expect("start runtime");
    let set_auto =
        preinstalled::parse_command(&json!({ "type": "set-auto-install", "enabled": true }))
            .unwrap();
    let snapshot = preinstalled::execute_command(&runtime, set_auto)
        .await
        .expect("explicit command repairs typed settings");
    assert_eq!(snapshot["autoInstallEnabled"], json!(true));
    assert_eq!(snapshot["runtimeAvailable"], json!(true));
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(&setting_path).unwrap()).unwrap();
    assert_eq!(stored["preinstalledToolsAutoInstall"], json!(true));
    assert_eq!(stored["preinstalledToolsAgentDisabled"], json!([]));
    assert_eq!(stored["localePreference"], json!("zh-CN"));
    assert_eq!(stored["unrelated"]["keep"], json!(true));
    installer.dispose().await.expect("dispose");
}

#[tokio::test]
async fn init_failure_keeps_unavailable_snapshot_and_subscription_replay() {
    let manager = PlatformManager::new();
    let runtime = manager.preinstalled_runtime();
    let mut config = PreinstalledToolsRuntimeConfig::new(
        PathBuf::from("relative-preinstalled-root"),
        PathBuf::from("relative-config"),
    );
    config.transport = Some(never_transport());
    config.auto_prepare = false;
    let error = match runtime.start(config).await {
        Ok(_) => panic!("relative data root must fail"),
        Err(error) => error,
    };
    assert_eq!(error.kind().debug_name(), "invalid-input");
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot["runtimeAvailable"], json!(false));
    assert_eq!(
        snapshot["unavailableReason"],
        json!("installer-init-failed")
    );
    assert_eq!(snapshot["tools"], json!([]));
    assert_eq!(snapshot["autoInstallEnabled"], json!(false));
    let replay = witcode_desktop_lib::platform::subscription_initial_payloads_for(
        &manager,
        "onPreinstalledToolsState",
    );
    assert_eq!(replay, vec![snapshot]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_command_reports_initializing_unavailable_and_available_branches() {
    let prepare = || {
        preinstalled::parse_command(&json!({ "type": "prepare", "toolId": "ripgrep" }))
            .expect("valid prepare command")
    };

    // Initializing: runtime not started yet.
    let initializing = Arc::new(PreinstalledToolsRuntime::new());
    let error = preinstalled::execute_command(&initializing, prepare())
        .await
        .expect_err("initializing runtime must reject commands");
    assert!(error.contains("not ready (initializing)"), "{error}");
    assert!(error.contains("prepare"), "{error}");
    assert!(!error.chars().any(char::is_control), "{error}");
    assert!(!error.contains('\\') && !error.contains('/'), "{error}");
    assert!(error.len() < 300, "error was not bounded: {}", error.len());

    // Unavailable after init failure: honest neutral message (old T1 wording removed).
    let unavailable = Arc::new(PreinstalledToolsRuntime::new());
    let mut config = PreinstalledToolsRuntimeConfig::new(
        PathBuf::from("relative-preinstalled-root"),
        PathBuf::from("relative-config"),
    );
    config.transport = Some(never_transport());
    config.auto_prepare = false;
    let start_error = match unavailable.start(config).await {
        Ok(_) => panic!("relative root must fail"),
        Err(error) => error,
    };
    assert_eq!(start_error.kind().debug_name(), "invalid-input");
    let error = preinstalled::execute_command(&unavailable, prepare())
        .await
        .expect_err("unavailable runtime must reject commands");
    assert!(error.contains("unavailable"), "{error}");
    assert!(error.contains("预装工具安装器当前不可用"), "{error}");
    assert!(!error.contains("本版本未内置"), "{error}");
    assert!(error.contains("prepare"), "{error}");
    assert!(!error.chars().any(char::is_control), "{error}");
    assert!(!error.contains('\\') && !error.contains('/'), "{error}");
    assert!(error.len() < 300, "error was not bounded: {}", error.len());

    // Available: the same command reaches the real installer (unknown tool is an explicit,
    // bounded, path-free runtime error rather than unavailable/initializing).
    let root = TempDir::new("execute-branches");
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(base_config(&root))
        .await
        .expect("start runtime");
    let error = preinstalled::execute_command(&runtime, prepare())
        .await
        .expect_err("unknown tool must fail");
    assert!(error.contains("(runtime)"), "{error}");
    assert!(error.contains("unknown tool id"), "{error}");
    assert!(!error.contains("unavailable"), "{error}");
    assert!(!error.contains("not ready"), "{error}");
    assert!(!error.chars().any(char::is_control), "{error}");
    assert!(!error.contains('\\') && !error.contains('/'), "{error}");
    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_start_leaves_process_environment_untouched() {
    let root = TempDir::new("process-env");
    let mut config = base_config(&root);
    config.publish_environment = true;
    let expected_bin = PreinstalledToolsPaths::resolve(&config.data_root, config.release)
        .expect("resolve release paths")
        .bin_dir;

    // A host resolving before installer completion still observes the publication.
    let early_handle = witcode_desktop_lib::platform::preinstalled_environment();
    assert!(
        early_handle
            .child_env_overrides()
            .expect("overrides")
            .is_empty(),
        "prepublication handle must fail closed"
    );
    let before_path = std::env::var_os("PATH");
    let before_marker = std::env::var_os("WITCODE_PREINSTALLED_TOOLS_AVAILABLE");

    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime.start(config.clone()).await.expect("start runtime");
    let overrides: std::collections::HashMap<_, _> = early_handle
        .child_env_overrides_with_path(before_path.as_deref())
        .expect("overrides")
        .into_iter()
        .collect();
    let entries: Vec<_> = std::env::split_paths(overrides.get("PATH").expect("PATH")).collect();
    assert_eq!(
        entries.first().map(|entry| entry.as_path()),
        Some(expected_bin.as_path())
    );
    assert_eq!(
        overrides
            .get("WITCODE_PREINSTALLED_TOOLS_AVAILABLE")
            .unwrap(),
        "1"
    );
    assert_eq!(std::env::var_os("PATH"), before_path);
    assert_eq!(
        std::env::var_os("WITCODE_PREINSTALLED_TOOLS_AVAILABLE"),
        before_marker
    );

    installer.dispose().await.expect("dispose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_start_keeps_unavailable_snapshot_and_process_environment_untouched() {
    let before_path = std::env::var_os("PATH");
    let before_marker = std::env::var_os("WITCODE_PREINSTALLED_TOOLS_AVAILABLE");
    let mut config = PreinstalledToolsRuntimeConfig::new(
        PathBuf::from("relative-preinstalled-root"),
        PathBuf::from("relative-config"),
    );
    config.transport = Some(never_transport());
    config.auto_prepare = false;
    config.publish_environment = true;
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let error = match runtime.start(config).await {
        Ok(_) => panic!("relative data root must fail"),
        Err(error) => error,
    };
    assert_eq!(error.kind().debug_name(), "invalid-input");
    assert_eq!(std::env::var_os("PATH"), before_path);
    assert_eq!(
        std::env::var_os("WITCODE_PREINSTALLED_TOOLS_AVAILABLE"),
        before_marker
    );
    assert_eq!(runtime.snapshot()["runtimeAvailable"], json!(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn download_transport_applies_proxy_settings_and_fails_closed_without_leaking_credentials() {
    let root = TempDir::new("proxy-settings");
    let mut config = base_config(&root);
    config.transport = None;
    std::fs::create_dir_all(&config.config_dir).expect("create config dir");
    let setting_path = config.config_dir.join("setting.json");

    // Missing setting.json means no explicit proxy: the real reqwest transport builds with
    // reqwest's system-proxy behaviour and the runtime still starts.
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start without setting.json");
    assert_eq!(runtime.snapshot()["runtimeAvailable"], json!(true));
    installer.dispose().await.expect("dispose");

    // Valid app proxy settings (`httpProxy` / `httpProxyNoProxy`) build successfully.
    std::fs::write(
        &setting_path,
        serde_json::to_vec_pretty(&json!({
            "httpProxy": "http://127.0.0.1:7890",
            "httpProxyNoProxy": "localhost, 127.0.0.1"
        }))
        .unwrap(),
    )
    .expect("write valid proxy settings");
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let installer = runtime
        .start(config.clone())
        .await
        .expect("start with valid proxy settings");
    assert_eq!(runtime.snapshot()["runtimeAvailable"], json!(true));
    installer.dispose().await.expect("dispose");

    // Every invalid configuration fails startup closed with a fixed, credential-free detail.
    let missing_ca = root.path().join("missing-ca.pem");
    let cases: Vec<(&str, Value, &str)> = vec![
        (
            "invalid-proxy-url",
            json!({ "httpProxy": "ftp://user:supersecret@127.0.0.1:21" }),
            "unsupported-proxy-scheme",
        ),
        (
            "socks",
            json!({ "httpProxy": "socks5://user:supersecret@127.0.0.1:1080" }),
            "unsupported-proxy-scheme",
        ),
        (
            "setting-type",
            json!({ "httpProxy": 123 }),
            "invalid-setting-type",
        ),
        (
            "invalid-no-proxy",
            json!({ "httpProxy": "http://127.0.0.1:7890", "httpProxyNoProxy": "bad host:port" }),
            "invalid-no-proxy",
        ),
        (
            "missing-ca",
            json!({
                "httpProxy": "http://127.0.0.1:7890",
                "httpProxyCaCertPath": missing_ca.to_string_lossy()
            }),
            "certificate-file",
        ),
    ];
    for (label, setting, expected_detail) in cases {
        std::fs::write(
            &setting_path,
            serde_json::to_vec_pretty(&setting).expect("serialize setting"),
        )
        .expect("write proxy setting");
        let runtime = Arc::new(PreinstalledToolsRuntime::new());
        let error = match runtime.start(config.clone()).await {
            Ok(_) => panic!("{label}: invalid proxy settings must fail closed"),
            Err(error) => error,
        };
        assert_eq!(error.kind().debug_name(), "network", "{label}");
        let detail = error.detail().unwrap_or("");
        assert!(
            detail.contains(expected_detail),
            "{label}: unexpected detail {detail:?}"
        );
        let rendered = format!("{error:?} {error} {detail}");
        assert!(!rendered.contains("supersecret"), "{label}: {rendered}");
        assert!(!rendered.contains("user:"), "{label}: {rendered}");
        assert!(!rendered.contains("missing-ca.pem"), "{label}: {rendered}");
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot["runtimeAvailable"], json!(false), "{label}");
        assert_eq!(
            snapshot["unavailableReason"],
            json!("installer-init-failed"),
            "{label}"
        );
    }

    // Corrupt setting.json also fails closed (settings-file category, no path/content echo).
    std::fs::write(&setting_path, b"{ not valid json").expect("write corrupt settings");
    let runtime = Arc::new(PreinstalledToolsRuntime::new());
    let error = match runtime.start(config).await {
        Ok(_) => panic!("corrupt settings must fail closed"),
        Err(error) => error,
    };
    assert_eq!(error.kind().debug_name(), "network");
    assert!(
        error
            .detail()
            .is_some_and(|detail| detail.contains("settings-file")),
        "unexpected detail: {:?}",
        error.detail()
    );
    let rendered = format!("{error:?} {error}");
    assert!(!rendered.contains("setting.json"), "{rendered}");
    assert_eq!(
        runtime.snapshot()["unavailableReason"],
        json!("installer-init-failed")
    );
}

#[test]
fn preinstalled_bin_dir_layout_and_node_lookup_follow_release_rules() {
    let root = TempDir::new("bin-dir");
    let data_root = root.path().join("appdata");
    let bin_dir = preinstalled::bin_dir_for_data_root(&data_root).expect("bin dir");
    let runtime_env = std::env::var("WITCODE_RUNTIME_ENV").unwrap_or_default();
    let product_flavor = if cfg!(debug_assertions) {
        PreinstalledToolsRelease::Development
    } else {
        PreinstalledToolsRelease::Production
    };
    let expected_release = witcode_preinstalled::resolve_preinstalled_tools_release(
        runtime_env.trim(),
        product_flavor,
    );
    assert_eq!(
        bin_dir,
        data_root
            .join("preinstalled-tools")
            .join(expected_release.as_str())
            .join("bin")
    );
    assert!(preinstalled::resolve_preinstalled_node_binary(&bin_dir).is_none());

    std::fs::create_dir_all(&bin_dir).expect("create preinstalled bin dir");
    let node_file = bin_dir.join(if cfg!(windows) { "node.exe" } else { "node" });
    std::fs::write(&node_file, b"stub").expect("write node stub");
    assert_eq!(
        preinstalled::resolve_preinstalled_node_binary(&bin_dir),
        Some(node_file)
    );

    // Relative data roots fail closed instead of resolving against the cwd.
    assert!(preinstalled::bin_dir_for_data_root(Path::new("relative-root")).is_err());
}

#[test]
fn parse_command_is_strict_with_exact_contract_shapes() {
    assert_eq!(
        preinstalled::parse_command(&json!({ "type": "set-auto-install", "enabled": false }))
            .unwrap(),
        PreinstalledToolsCommand::SetAutoInstall { enabled: false }
    );
    assert_eq!(
        preinstalled::parse_command(
            &json!({ "type": "set-agent-enabled", "toolId": "ripgrep", "enabled": true })
        )
        .unwrap(),
        PreinstalledToolsCommand::SetAgentEnabled {
            tool_id: "ripgrep".to_owned(),
            enabled: true,
        }
    );
    for command_type in ["sync-entries", "prepare", "cancel", "delete"] {
        let parsed =
            preinstalled::parse_command(&json!({ "type": command_type, "toolId": "node-20" }))
                .unwrap_or_else(|error| panic!("{command_type}: {error}"));
        assert_eq!(parsed.command_type(), command_type);
    }
    for bad in [
        json!(null),
        json!("prepare"),
        json!([]),
        json!({}),
        json!({ "type": "unknown" }),
        json!({ "type": "set-auto-install" }),
        json!({ "type": "set-auto-install", "enabled": "yes" }),
        json!({ "type": "set-auto-install", "enabled": true, "extra": 1 }),
        json!({ "type": "prepare" }),
        json!({ "type": "prepare", "toolId": "Bad_ID" }),
        json!({ "type": "prepare", "toolId": "-bad" }),
        json!({ "type": "prepare", "toolId": "a".repeat(81) }),
        json!({ "type": "prepare", "toolId": "ok", "extra": true }),
        json!({ "type": "set-agent-enabled", "toolId": "ok" }),
        json!({ "type": "set-agent-enabled", "toolId": "ok", "enabled": 1 }),
    ] {
        let error = preinstalled::parse_command(&bad).unwrap_err();
        assert!(
            error.starts_with("invalid arguments for executePreinstalledToolsCommand:"),
            "{bad}: {error}"
        );
        assert!(!error.chars().any(char::is_control), "{bad}: {error}");
        assert!(
            !error.contains('\\') && !error.contains('/'),
            "{bad}: {error}"
        );
        assert!(error.len() < 400, "error was not bounded: {}", error.len());
    }
    let control = preinstalled::parse_command(&json!({ "type": "bad\n\u{0007}name" })).unwrap_err();
    assert!(!control.chars().any(char::is_control), "{control}");
}

#[test]
fn chrome_extension_bridge_status_reports_real_directory_without_creating_it() {
    let root = TempDir::new("chrome-ext");
    let app_data = root.path().join("app-data");
    std::fs::create_dir_all(&app_data).expect("create app data dir");
    let status = execute::chrome_extension_bridge_status_in_data_dir(Some(&app_data));
    let expected = app_data.join("browser").join("chrome-extension");
    assert_eq!(
        status["extensionDirectory"],
        json!(expected.to_string_lossy())
    );
    assert_eq!(status["listening"], json!(false));
    assert_eq!(status["browsers"], json!([]));
    assert!(
        !app_data.join("browser").exists(),
        "read-only status query must not create the directory"
    );
    assert_eq!(
        execute::chrome_extension_bridge_status_in_data_dir(None)["extensionDirectory"],
        json!("")
    );
}
