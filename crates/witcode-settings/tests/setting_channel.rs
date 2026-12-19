mod support;

type HookCall = (PathBuf, Option<String>);

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use tempfile::tempdir;
use witcode_rpc::Value;
use witcode_settings::channels::register_setting_channel;
use witcode_settings::setting::schema::default_settings;
use witcode_settings::{SettingService, SettingServiceOptions};
use witcode_storage::paths::WitcodeEnv;

fn setting_service(
    root: &Path,
    configure: impl FnOnce(&mut SettingServiceOptions),
) -> Arc<SettingService> {
    let mut options = SettingServiceOptions::new(test_paths(root));
    options.settings_parse_retry_delay_ms = 1;
    configure(&mut options);
    Arc::new(SettingService::new(options))
}

#[tokio::test]
async fn channel_get_update_events_and_unknowns() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let paths = test_paths(root);
    let service = setting_service(root, |_| {});
    let harness = Harness::new(Duration::from_millis(100)).await;
    register_setting_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("setting");

    // Default read: no settings file is created for a missing file with no pending migrations.
    let response = channel.call("get", args(vec![])).await.unwrap();
    let settings = to_json(&response);
    assert_eq!(settings["locale"], "zh-CN");
    assert_eq!(settings["localePreference"], "system");
    assert_eq!(settings["enabledBuiltinAgentCliProviders"], json!(["glm"]));
    assert_eq!(settings["recentProjects"], json!([]));
    assert_eq!(
        settings["embeddedBrowserViewportPreference"],
        json!({ "mode": "normal", "viewport": { "width": 393, "height": 852 }, "zoom": "fit" })
    );
    assert_eq!(settings["taskAutoArchiveOlderThanDays"], 30);
    assert_eq!(settings["toolSearchMode"], "off");
    assert!(!paths.bootstrap_setting_file().exists());

    // Host-private onDidUpdate subscription through listen().
    let mut subscription = channel
        .listen("onDidUpdate", args(vec![]))
        .await
        .expect("onDidUpdate listen");

    let patch = json!({
        "locale": "ja-JP",
        "recentProjects": ["/a", "/b", "/a"],
        "terminalFontFamily": "  Fira Code  ",
        "httpProxy": "   "
    });
    let result = channel
        .call("update", args(vec![patch]))
        .await
        .expect("update should succeed");
    assert!(matches!(result, Value::Undefined));

    let event = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
        .await
        .expect("event timeout")
        .expect("event value");
    let event = to_json(&event);
    let mut keys: Vec<String> = event["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "httpProxy",
            "locale",
            "recentProjects",
            "terminalFontFamily"
        ]
    );

    let settings = to_json(&channel.call("get", args(vec![])).await.unwrap());
    assert_eq!(settings["locale"], "ja-JP");
    assert_eq!(settings["localePreference"], "ja-JP");
    assert_eq!(settings["terminalFontFamily"], "Fira Code");
    assert_eq!(settings["recentProjects"], json!(["/a", "/b"]));
    assert!(
        settings.get("httpProxy").is_none(),
        "normalized undefined removes httpProxy"
    );

    // Persisted legacy locale fields are downgraded; ui* fields carry the real choice.
    let raw_text = std::fs::read_to_string(paths.bootstrap_setting_file()).unwrap();
    assert!(
        !raw_text.ends_with('\n'),
        "no trailing newline in setting.json"
    );
    let raw = read_json(&paths.bootstrap_setting_file());
    assert_eq!(raw["locale"], "en-US");
    assert_eq!(raw["localePreference"], "en-US");
    assert_eq!(raw["uiLocale"], "ja-JP");
    assert_eq!(raw["uiLocalePreference"], "ja-JP");
    assert!(raw.get("httpProxy").is_none());
    assert!(raw.get("uiLocalePreference").is_some());

    // Unknown method produces a structured error; unknown event fails the
    // ServerChannel::listen call (which the witcode-rpc client surfaces as a closed
    // subscription stream).
    let error = channel
        .call("doesNotExist", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Method not found: doesNotExist");
    {
        use witcode_rpc::ServerChannel;
        let direct = witcode_settings::channels::SettingChannel::new(Arc::clone(&service));
        let error = match ServerChannel::<String>::listen(
            &direct,
            Arc::new("ctx".to_string()),
            "onSomething",
            Value::Undefined,
            Arc::new(|_| {}),
        ) {
            Ok(_) => panic!("unknown event must be rejected by listen()"),
            Err(error) => error,
        };
        assert_eq!(error.message(), "Event not found: onSomething");
    }
    let mut bad_subscription = channel
        .listen("onSomething", args(vec![]))
        .await
        .expect("witcode-rpc client listen returns a subscription proxy");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), bad_subscription.recv())
            .await
            .expect("EventError should close the stream")
            .is_none()
    );

    // Invalid patch rejected.
    let error = channel
        .call("update", args(vec![json!({ "locale": "fr-FR" })]))
        .await
        .unwrap_err();
    assert!(error.message().contains("Invalid settings patch"));
    let error = channel
        .call("update", args(vec![json!([1, 2, 3])]))
        .await
        .unwrap_err();
    assert!(error.message().contains("Invalid settings patch"));

    // Disposing the subscription stops updates from reaching it.
    subscription.dispose();
    channel
        .call("update", args(vec![json!({ "locale": "en-US" })]))
        .await
        .unwrap();
    let after = to_json(&channel.call("get", args(vec![])).await.unwrap());
    assert_eq!(after["locale"], "en-US");
}

#[tokio::test]
async fn direct_update_cas_recent_projects_and_validation() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let service = setting_service(root, |_| {});

    // CAS is required for any write containing providerFamilyConnectionSelections.
    let error = service
        .update(
            &json!({ "providerFamilyConnectionSelections": { "zai": { "kind": "start-plan" } } }),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Account connection CAS required");

    let expected = json!({ "providerFamilyDomainUpdatedAt": 0 });
    service
        .update(
            &json!({ "providerFamilyConnectionSelections": { "zai": { "kind": "start-plan" } } }),
            Some(&expected),
        )
        .await
        .unwrap();
    let settings = service.get().await.unwrap();
    let first_updated_at = settings["providerFamilyDomainUpdatedAt"].as_i64().unwrap();
    assert!(first_updated_at >= 1);
    assert_eq!(
        settings["providerFamilyConnectionSelections"],
        json!({ "zai": { "kind": "start-plan" } })
    );

    // Stale domain snapshot is rejected.
    let stale = json!({
        "providerFamilyDomain": "bigmodel",
        "providerFamilyDomainUpdatedAt": first_updated_at,
        "providerFamilyConnectionSelections": { "zai": { "kind": "start-plan" } }
    });
    let error = service
        .update(&json!({ "providerFamilyDomain": "zai" }), Some(&stale))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Account connection settings changed");

    // Matching snapshot succeeds; selections must match as well.
    let expected = json!({
        "providerFamilyDomainUpdatedAt": first_updated_at,
        "providerFamilyConnectionSelections": { "zai": { "kind": "start-plan" } }
    });
    service
        .update(&json!({ "providerFamilyDomain": "zai" }), Some(&expected))
        .await
        .unwrap();
    assert_eq!(service.get().await.unwrap()["providerFamilyDomain"], "zai");

    // Any new connection-selection write bumps updatedAt monotonically, even when the
    // patch carries an explicit smaller timestamp.
    let expected = json!({
        "providerFamilyDomain": "zai",
        "providerFamilyDomainUpdatedAt": first_updated_at,
        "providerFamilyConnectionSelections": { "zai": { "kind": "start-plan" } }
    });
    service
        .update(
            &json!({
                "providerFamilyConnectionSelections": {
                    "bigmodel": {
                        "kind": "team-coding-plan",
                        "productId": "prod",
                        "organizationId": "org",
                        "projectId": "proj"
                    }
                },
                "providerFamilyDomainUpdatedAt": 100
            }),
            Some(&expected),
        )
        .await
        .unwrap();
    let settings = service.get().await.unwrap();
    assert_eq!(
        settings["providerFamilyDomainUpdatedAt"].as_i64().unwrap(),
        first_updated_at + 1
    );
    assert_eq!(
        settings["providerFamilyConnectionSelections"]["bigmodel"]["kind"],
        "team-coding-plan"
    );

    // recentProjects dedupes preserving order and truncates to 10.
    service
        .update(
            &json!({ "recentProjects": ["1", "2", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12"] }),
            None,
        )
        .await
        .unwrap();
    let settings = service.get().await.unwrap();
    assert_eq!(
        settings["recentProjects"],
        json!(["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"])
    );

    // Unknown patch fields are stripped by the patch schema; update still succeeds.
    service
        .update(&json!({ "unknownField": true }), None)
        .await
        .unwrap();

    let error = service.update(&json!([]), None).await.unwrap_err();
    assert!(error.message().contains("Invalid settings patch"));
}

#[tokio::test]
async fn corrupt_json_is_quarantined_and_invalid_schema_returns_defaults() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let paths = test_paths(root);
    let settings_file = paths.bootstrap_setting_file();
    std::fs::create_dir_all(settings_file.parent().unwrap()).unwrap();
    std::fs::write(&settings_file, "{not json").unwrap();

    let service = setting_service(root, |_| {});
    let settings = service.get().await.unwrap();
    let defaults = default_settings();
    assert_eq!(settings["locale"], defaults["locale"]);
    assert_eq!(settings["enabledBuiltinAgentCliProviders"], json!(["glm"]));
    assert!(!settings_file.exists(), "corrupt file is renamed away");

    let parent = settings_file.parent().unwrap();
    let backups: Vec<PathBuf> = std::fs::read_dir(parent)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("setting.json.corrupt-"))
        })
        .collect();
    assert_eq!(backups.len(), 1, "backup file created");
    assert_eq!(std::fs::read_to_string(&backups[0]).unwrap(), "{not json");

    // Schema-invalid JSON returns defaults but is NOT quarantined.
    std::fs::write(&settings_file, r#"{"locale":"xx-YY"}"#).unwrap();
    let settings = service.get().await.unwrap();
    assert_eq!(settings["locale"], "zh-CN");
    assert!(settings_file.exists());
    assert!(std::fs::read_to_string(&settings_file)
        .unwrap()
        .contains("xx-YY"));
}

#[tokio::test]
async fn pending_migrations_are_persisted_on_get() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    // 1) taskAutoArchiveResetVersion migration.
    {
        let case_root = root.join("archive");
        let paths = test_paths(&case_root);
        std::fs::create_dir_all(paths.bootstrap_setting_file().parent().unwrap()).unwrap();
        std::fs::write(
            paths.bootstrap_setting_file(),
            r#"{"taskAutoArchiveEnabled":true,"taskAutoArchiveResetVersion":0}"#,
        )
        .unwrap();
        let service = setting_service(&case_root, |_| {});
        let settings = service.get().await.unwrap();
        assert_eq!(settings["taskAutoArchiveEnabled"], json!(false));
        assert_eq!(settings["taskAutoArchiveResetVersion"], json!(1));
        let raw = read_json(&paths.bootstrap_setting_file());
        assert_eq!(raw["taskAutoArchiveEnabled"], json!(false));
        assert_eq!(raw["taskAutoArchiveResetVersion"], json!(1));
        assert_eq!(raw["locale"], "zh-CN");
        assert_eq!(raw["uiLocale"], "zh-CN");
    }

    // 2) Legacy non-zh/en locale in old fields is downgraded on disk, new fields carry it.
    {
        let case_root = root.join("locale");
        let paths = test_paths(&case_root);
        std::fs::create_dir_all(paths.bootstrap_setting_file().parent().unwrap()).unwrap();
        std::fs::write(paths.bootstrap_setting_file(), r#"{"locale":"ja-JP"}"#).unwrap();
        let service = setting_service(&case_root, |_| {});
        let settings = service.get().await.unwrap();
        assert_eq!(settings["locale"], "ja-JP");
        assert_eq!(settings["localePreference"], "ja-JP");
        let raw = read_json(&paths.bootstrap_setting_file());
        assert_eq!(raw["locale"], "en-US");
        assert_eq!(raw["uiLocale"], "ja-JP");
        assert_eq!(raw["localePreference"], "en-US");
        assert_eq!(raw["uiLocalePreference"], "ja-JP");
    }

    // 3) Legacy account-connection fields migrate into providerFamilyConnectionSelections.
    {
        let case_root = root.join("account");
        let paths = test_paths(&case_root);
        std::fs::create_dir_all(paths.bootstrap_setting_file().parent().unwrap()).unwrap();
        std::fs::write(
            paths.bootstrap_setting_file(),
            r#"{"modelProviderFamilyModes":{"zai":"codingPlan"},"modelProviderFamilySelectedKeys":{"zai":"coding-plan:builtin:zai-start-plan"}}"#,
        )
        .unwrap();
        let service = setting_service(&case_root, |_| {});
        let settings = service.get().await.unwrap();
        assert_eq!(
            settings["providerFamilyConnectionSelections"],
            json!({ "zai": { "kind": "start-plan" } })
        );
        let raw = read_json(&paths.bootstrap_setting_file());
        assert_eq!(
            raw["providerFamilyConnectionSelections"]["zai"]["kind"],
            "start-plan"
        );
        assert_eq!(raw["modelProviderFamilyModes"]["zai"], "codingPlan");
    }

    // 4) Incomplete legacy team connections keep rollback fields and drop the schema
    //    default selections on a regular update.
    {
        let case_root = root.join("incomplete");
        let paths = test_paths(&case_root);
        std::fs::create_dir_all(paths.bootstrap_setting_file().parent().unwrap()).unwrap();
        std::fs::write(
            paths.bootstrap_setting_file(),
            r#"{"closeToTrayOnWindowsMigrationInitialized":true,"messageStreamShowReasoningMigrationInitialized":true,"modelProviderFamilyModes":{},"modelProviderFamilySelectedKeys":{"zai":"team-plan:builtin:zai-coding-plan:product:project"}}"#,
        )
        .unwrap();
        let service = setting_service(&case_root, |_| {});
        service
            .update(&json!({ "locale": "en-US" }), None)
            .await
            .unwrap();
        let raw = read_json(&paths.bootstrap_setting_file());
        assert!(raw.get("providerFamilyConnectionSelections").is_none());
        assert_eq!(
            raw["modelProviderFamilySelectedKeys"]["zai"],
            "team-plan:builtin:zai-coding-plan:product:project"
        );
    }
}

#[tokio::test]
async fn user_instructions_channel() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let paths = test_paths(root);
    let instructions_file = paths.agent_user_instructions_file();
    let service = setting_service(root, |_| {});
    let harness = Harness::new(Duration::from_millis(100)).await;
    register_setting_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("setting");

    // Missing file -> empty content with filePath.
    let response = to_json(
        &channel
            .call("getUserInstructions", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(response["content"], "");
    assert_eq!(
        response["filePath"],
        instructions_file.to_string_lossy().as_ref()
    );

    let content = "  # Instructions\n\nPrefer small diffs.  \n";
    let saved = channel
        .call("saveUserInstructions", args(vec![json!(content)]))
        .await
        .unwrap();
    let saved = to_json(&saved);
    assert_eq!(
        saved["filePath"],
        instructions_file.to_string_lossy().as_ref()
    );
    assert_eq!(
        std::fs::read_to_string(&instructions_file).unwrap(),
        content
    );

    let read_back = to_json(
        &channel
            .call("getUserInstructions", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(read_back["content"], content);

    // Oversized content is rejected with upstream code and leaves the file intact.
    let oversized = "x".repeat(102_401);
    let error = channel
        .call("saveUserInstructions", args(vec![json!(oversized)]))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_code(&error).as_deref(),
        Some("user_instructions_too_large")
    );
    assert_eq!(error.message(), "user instructions exceed 102400 bytes");
    assert_eq!(
        std::fs::read_to_string(&instructions_file).unwrap(),
        content
    );

    let error = channel
        .call("saveUserInstructions", args(vec![json!(123)]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "content must be a string (got number)");

    // Exact boundary (102400 UTF-8 bytes) is accepted.
    let boundary = "y".repeat(102_400);
    channel
        .call("saveUserInstructions", args(vec![json!(boundary)]))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&instructions_file).unwrap().len(),
        102_400
    );
}

#[tokio::test]
async fn update_data_base_dir_migrates_copies_exclusions_and_commits_pointer() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let paths = test_paths(root);
    let source_v2 = root.join(".witcode").join("v2");
    std::fs::create_dir_all(source_v2.join("notes")).unwrap();
    std::fs::write(source_v2.join("notes").join("a.txt"), "hello").unwrap();
    std::fs::write(source_v2.join(".data-directory-migration.jsonl"), "{}").unwrap();
    std::fs::write(source_v2.join("tasks-index.sqlite-wal"), "wal").unwrap();
    {
        let connection = rusqlite::Connection::open(source_v2.join("tasks-index.sqlite")).unwrap();
        connection
            .execute_batch("CREATE TABLE meta (k TEXT); INSERT INTO meta VALUES ('kept');")
            .unwrap();
    }

    let hook_calls: Arc<Mutex<Vec<HookCall>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_calls_for_cb = Arc::clone(&hook_calls);
    let settings_file_for_cb = paths.bootstrap_setting_file();
    let service = setting_service(root, move |options| {
        options.share_credential_key_with_data_root = Some(Arc::new(move |target: &Path| {
            let raw_now = std::fs::read_to_string(&settings_file_for_cb)
                .ok()
                .and_then(|text| serde_json::from_str::<Json>(&text).ok());
            hook_calls_for_cb.lock().unwrap().push((
                target.to_path_buf(),
                raw_now
                    .and_then(|value| value.get("dataBaseDir").cloned())
                    .and_then(|value| value.as_str().map(str::to_string)),
            ));
            Ok(())
        }));
    });

    let target_root = root.join("new-data-root");
    let target_str = target_root.to_string_lossy().into_owned();

    service
        .update_data_base_dir(Some(&target_str))
        .await
        .expect("migration should succeed");

    // Hook ran before the pointer commit.
    let calls = hook_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, target_root);
    assert!(
        calls[0].1.is_none(),
        "pointer not yet committed when hook runs"
    );

    let settings = service.get().await.unwrap();
    assert_eq!(settings["dataBaseDir"], json!(target_str));
    assert_eq!(service.current_data_base_dir(), target_root);

    let raw = read_json(&paths.bootstrap_setting_file());
    assert_eq!(raw["dataBaseDir"], json!(target_str));
    let selection_id = raw["dataDirectorySelectionId"]
        .as_str()
        .expect("selection id written");
    assert!(uuid::Uuid::parse_str(selection_id).is_ok());

    let target_v2 = target_root.join(".witcode").join("v2");
    assert_eq!(
        std::fs::read_to_string(target_v2.join("notes").join("a.txt")).unwrap(),
        "hello"
    );
    assert!(
        !target_v2.join("setting.json").exists(),
        "setting.json excluded"
    );
    assert!(
        !target_v2.join(".data-directory-migration.jsonl").exists(),
        "migration receipt excluded"
    );
    assert!(
        !target_v2.join("tasks-index.sqlite-wal").exists(),
        "sqlite sidecars excluded"
    );
    let target_db = rusqlite::Connection::open(target_v2.join("tasks-index.sqlite")).unwrap();
    let kept: String = target_db
        .query_row("SELECT k FROM meta", [], |row| row.get(0))
        .unwrap();
    assert_eq!(kept, "kept");
    drop(target_db);

    // Same-directory update keeps the existing selection id.
    service
        .update_data_base_dir(Some(&target_str))
        .await
        .unwrap();
    let raw = read_json(&paths.bootstrap_setting_file());
    assert_eq!(raw["dataDirectorySelectionId"].as_str(), Some(selection_id));
    assert_eq!(hook_calls.lock().unwrap().len(), 2);

    // Updating back to the default base removes dataBaseDir and rotates the selection id.
    service.update_data_base_dir(None).await.unwrap();
    let settings = service.get().await.unwrap();
    assert!(settings.get("dataBaseDir").is_none());
    let raw = read_json(&paths.bootstrap_setting_file());
    assert!(raw.get("dataBaseDir").is_none());
    let rotated = raw["dataDirectorySelectionId"].as_str().unwrap();
    assert_ne!(rotated, selection_id);
    assert_eq!(service.current_data_base_dir(), root);

    // Overlapping targets are rejected as unverified without touching the pointer.
    let overlap = root.join(".witcode").join("v2").join("sub");
    let error = service
        .update_data_base_dir(Some(overlap.to_string_lossy().as_ref()))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_code(&error).as_deref(),
        Some("DATA_BASE_DIR_MIGRATION_UNVERIFIED")
    );
    assert!(error.message().contains("could not be verified"));
    let raw_after = read_json(&paths.bootstrap_setting_file());
    assert!(raw_after.get("dataBaseDir").is_none());
    assert_eq!(
        raw_after["dataDirectorySelectionId"].as_str(),
        Some(rotated)
    );
}

#[tokio::test]
async fn data_base_dir_managed_and_forbidden_target_errors() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    // Desktop-managed mode rejects both updateDataBaseDir and patches carrying dataBaseDir.
    let managed = setting_service(root, |options| {
        options.desktop_data_directory_managed = true;
    });
    let error = managed
        .update_data_base_dir(Some("D:\\data"))
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Use the Desktop data directory migration command"
    );
    let error = managed
        .update(&json!({ "dataBaseDir": null }), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Use the Desktop data directory migration command"
    );
    managed
        .update(&json!({ "locale": "en-US" }), None)
        .await
        .unwrap();

    // Windows forbidden install directory is rejected before any copy.
    let env_root = dir.path().join("win");
    std::fs::create_dir_all(&env_root).unwrap();
    let env = WitcodeEnv::from_pairs([("ProgramFiles", "C:\\Program Files")]);
    let paths = witcode_storage::paths::WitcodePaths::with_env_and_base(env, env_root.clone());
    let mut options = SettingServiceOptions::new(paths);
    options.platform = "win32".to_string();
    options.settings_parse_retry_delay_ms = 1;
    let windows_service = SettingService::new(options);
    let error = windows_service
        .update_data_base_dir(Some("C:\\Program Files\\WitCode\\data"))
        .await
        .unwrap_err();
    assert_eq!(
        rpc_code(&error).as_deref(),
        Some("DATA_BASE_DIR_FORBIDDEN_WINDOWS_INSTALL_DIR")
    );
    assert!(error.message().contains("C:\\Program Files\\WitCode"));
    assert!(
        std::fs::read_dir(&env_root).unwrap().next().is_none(),
        "forbidden target must be rejected before creating migration artifacts"
    );
}
