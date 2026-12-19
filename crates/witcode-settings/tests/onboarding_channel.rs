mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value as Json};
use support::*;
use tempfile::tempdir;
use witcode_rpc::Value;
use witcode_settings::channels::register_onboarding_record_channel;
use witcode_settings::onboarding::evidence::{
    agent_session_row_check, create_has_existing_local_task, has_any_agent_session_row,
    has_dir_entry, resolve_agent_session_db_path, ExistingLocalTaskEvidenceOptions,
    ResolveAgentSessionDbPathOptions,
};
use witcode_settings::onboarding::{
    no_existing_local_task, static_user_id, HasExistingLocalTaskFn, LoadUserIdFn,
    OnboardingRecordService, OnboardingRecordServiceOptions,
};
use witcode_storage::paths::{WitcodeEnv, WitcodePaths};

fn user_id_cell(initial: Option<&str>) -> (Arc<Mutex<Option<String>>>, LoadUserIdFn) {
    let cell = Arc::new(Mutex::new(initial.map(str::to_string)));
    let loader_cell = Arc::clone(&cell);
    let loader: LoadUserIdFn = Arc::new(move || {
        let value = loader_cell.lock().unwrap().clone();
        Box::pin(async move { Ok(value) })
    });
    (cell, loader)
}

fn entry(occupation: Option<&str>, mode: Option<&str>) -> Json {
    json!({
        "occupation": occupation,
        "interfaceMode": mode,
        "memoryEnabled": true,
        "proactiveSuggestionsEnabled": false,
        "completedAt": "2026-01-02T03:04:05.000Z"
    })
}

#[tokio::test]
async fn onboarding_full_channel_flow_persists_and_claims_records() {
    let dir = tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let record_file = paths.onboarding_record_file();
    let (user_cell, loader) = user_id_cell(None);
    let has_task = Arc::new(AtomicBool::new(false));
    let has_task_for_cb = Arc::clone(&has_task);
    let evidence: HasExistingLocalTaskFn = Arc::new(move || {
        let flag = has_task_for_cb.load(Ordering::SeqCst);
        Box::pin(async move { Ok(flag) })
    });
    let service = Arc::new(OnboardingRecordService::new(
        OnboardingRecordServiceOptions::new(record_file.clone(), loader, evidence),
    ));
    let harness = Harness::new(Duration::from_millis(100)).await;
    register_onboarding_record_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("onboarding-record");

    // Empty state.
    assert!(matches!(
        channel.call("getRecords", args(vec![])).await.unwrap(),
        Value::Null
    ));
    assert!(matches!(
        channel.call("getLatestEntry", args(vec![])).await.unwrap(),
        Value::Null
    ));
    assert!(matches!(
        channel
            .call("syncSettingsFromRecord", args(vec![]))
            .await
            .unwrap(),
        Value::Null
    ));
    assert_eq!(
        channel
            .call("shouldOnboard", args(vec![json!("device-1")]))
            .await
            .unwrap(),
        Value::Bool(true)
    );
    assert!(
        !record_file.exists(),
        "shouldOnboard(true) does not write a file"
    );

    // Anonymous append creates the file with version 2, device anchor and pending state.
    let result = channel
        .call(
            "appendRecord",
            args(vec![
                json!("device-1"),
                entry(Some("developer"), Some("coding")),
            ]),
        )
        .await
        .unwrap();
    assert!(matches!(result, Value::Undefined));
    assert_eq!(
        record_file,
        paths.app_config_dir().join("onboarding-record.json")
    );
    let raw_text = std::fs::read_to_string(&record_file).unwrap();
    assert!(!raw_text.ends_with('\n'));
    let raw: Json = serde_json::from_str(&raw_text).unwrap();
    assert_eq!(raw["version"], 2);
    assert_eq!(raw["deviceMid"], "device-1");
    assert_eq!(raw["entries"].as_array().unwrap().len(), 1);
    let first = &raw["entries"][0];
    assert_eq!(first["userId"], Json::Null);
    assert_eq!(first["occupation"], "developer");
    assert_eq!(first["interfaceMode"], "coding");
    assert_eq!(first["memoryEnabled"], true);
    assert_eq!(first["proactiveSuggestionsEnabled"], false);
    assert_eq!(first["completedAt"], "2026-01-02T03:04:05.000Z");
    assert_eq!(first["uploadState"], "pending");
    // Field order in the persisted JSON text mirrors upstream JSON.stringify output.
    let key_positions = |text: &str, keys: &[&str]| -> Vec<usize> {
        keys.iter()
            .map(|key| {
                text.find(&format!("\"{key}\""))
                    .unwrap_or_else(|| panic!("missing key {key}"))
            })
            .collect()
    };
    let top_keys = key_positions(&raw_text, &["version", "deviceMid", "entries", "decisions"]);
    assert!(
        top_keys.windows(2).all(|pair| pair[0] < pair[1]),
        "top-level order: {top_keys:?}"
    );
    let entry_keys = key_positions(
        &raw_text,
        &[
            "userId",
            "occupation",
            "interfaceMode",
            "memoryEnabled",
            "proactiveSuggestionsEnabled",
            "completedAt",
            "uploadState",
        ],
    );
    assert!(
        entry_keys.windows(2).all(|pair| pair[0] < pair[1]),
        "entry order: {entry_keys:?}"
    );

    // getLatestEntry / syncSettingsFromRecord for the anonymous user.
    let latest = to_json(&channel.call("getLatestEntry", args(vec![])).await.unwrap());
    assert_eq!(latest["occupation"], "developer");
    let sync = to_json(
        &channel
            .call("syncSettingsFromRecord", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(
        sync,
        json!({
            "onboardingOccupation": "developer",
            "proactiveSuggestionsEnabled": false,
            "memoryEnabled": true
        })
    );

    // Existing record suppresses onboarding for the same identity.
    assert_eq!(
        channel
            .call("shouldOnboard", args(vec![json!("device-1")]))
            .await
            .unwrap(),
        Value::Bool(false)
    );

    // Anonymous dismiss: entry exists -> no decision added (no-op).
    channel
        .call("dismissOnboarding", args(vec![json!("device-1")]))
        .await
        .unwrap();
    let raw = read_json(&record_file);
    assert!(raw["decisions"].as_array().unwrap().is_empty());

    // Logged-in user has no record -> claim moves the anonymous entry to the userId.
    *user_cell.lock().unwrap() = Some("user-1".to_string());
    channel
        .call("claimAnonymousRecord", args(vec![]))
        .await
        .unwrap();
    let raw = read_json(&record_file);
    assert_eq!(raw["entries"].as_array().unwrap().len(), 1);
    assert_eq!(raw["entries"][0]["userId"], "user-1");

    // Claim is idempotent and no-op when already recorded.
    channel
        .call("claimAnonymousRecord", args(vec![]))
        .await
        .unwrap();
    let raw = read_json(&record_file);
    assert_eq!(raw["entries"].as_array().unwrap().len(), 1);

    // updateRecordPreferences patches the current user's latest entry (and validates).
    channel
        .call(
            "updateRecordPreferences",
            args(vec![
                json!({ "memoryEnabled": false, "proactiveSuggestionsEnabled": true }),
            ]),
        )
        .await
        .unwrap();
    let raw = read_json(&record_file);
    assert_eq!(raw["entries"][0]["memoryEnabled"], false);
    assert_eq!(raw["entries"][0]["proactiveSuggestionsEnabled"], true);
    let error = channel
        .call(
            "updateRecordPreferences",
            args(vec![json!({ "memoryEnabled": "yes" })]),
        )
        .await
        .unwrap_err();
    assert!(error.message().contains("Invalid onboarding record entry"));
    let raw = read_json(&record_file);
    assert_eq!(raw["entries"][0]["memoryEnabled"], false);

    // Re-appending for the same userId replaces in place, resets uploadState pending
    // and clears that user's decisions.
    channel
        .call("dismissOnboarding", args(vec![json!("device-1")]))
        .await
        .unwrap();
    let raw = read_json(&record_file);
    assert!(
        raw["decisions"].as_array().unwrap().is_empty(),
        "entry exists -> dismiss no-op"
    );
    // User-2 gets dismissed.
    *user_cell.lock().unwrap() = Some("user-2".to_string());
    channel
        .call("dismissOnboarding", args(vec![json!("device-1")]))
        .await
        .unwrap();
    let raw = read_json(&record_file);
    let decisions = raw["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["userId"], "user-2");
    assert_eq!(decisions[0]["status"], "dismissed");
    assert_eq!(decisions[0]["reason"], "user_closed");
    assert!(decisions[0]["decidedAt"].as_str().unwrap().ends_with('Z'));

    // shouldOnboard for user-2 -> false without file changes (decision exists).
    assert_eq!(
        channel
            .call("shouldOnboard", args(vec![json!("device-1")]))
            .await
            .unwrap(),
        Value::Bool(false)
    );
    // New user-3 with existing local task -> false and existing_local_user decision.
    *user_cell.lock().unwrap() = Some("user-3".to_string());
    has_task.store(true, Ordering::SeqCst);
    assert_eq!(
        channel
            .call("shouldOnboard", args(vec![json!("device-1")]))
            .await
            .unwrap(),
        Value::Bool(false)
    );
    let raw = read_json(&record_file);
    let decision = raw["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["userId"] == "user-3")
        .expect("existing_local_user decision")
        .clone();
    assert_eq!(decision["status"], "existing_local_user");
    assert_eq!(decision["reason"], "existing_local_task");

    // user-4 with existing local task: first call writes decision, second is no-op.
    *user_cell.lock().unwrap() = Some("user-4".to_string());
    assert_eq!(
        channel
            .call("shouldOnboard", args(vec![json!("device-1")]))
            .await
            .unwrap(),
        Value::Bool(false)
    );
    let raw = read_json(&record_file);
    let user4_count = raw["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["userId"] == "user-4")
        .count();
    assert_eq!(user4_count, 1);

    // Append for user-4 replaces the decision and records the entry; deviceMid mismatch
    // keeps the existing anchor; unknown occupation passes record validation.
    channel
        .call(
            "appendRecord",
            args(vec![
                json!("device-other"),
                entry(Some("astronaut"), Some("office")),
            ]),
        )
        .await
        .unwrap();
    let raw = read_json(&record_file);
    assert_eq!(
        raw["deviceMid"], "device-1",
        "existing deviceMid is authoritative"
    );
    assert!(raw["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["userId"] != "user-4"));
    let latest = to_json(&channel.call("getLatestEntry", args(vec![])).await.unwrap());
    assert_eq!(latest["occupation"], "astronaut");
    assert_eq!(latest["interfaceMode"], "office");
    assert_eq!(latest["uploadState"], "pending");

    // syncSettingsFromRecord narrows unknown occupation to "other".
    let sync = to_json(
        &channel
            .call("syncSettingsFromRecord", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(sync["onboardingOccupation"], "other");
    assert_eq!(sync["memoryEnabled"], true);
    assert_eq!(sync["proactiveSuggestionsEnabled"], false);

    // null occupation / null prefs sync conservatively.
    *user_cell.lock().unwrap() = Some("user-5".to_string());
    channel
        .call(
            "appendRecord",
            args(vec![
                json!("device-1"),
                json!({
                    "occupation": null,
                    "interfaceMode": null,
                    "memoryEnabled": null,
                    "proactiveSuggestionsEnabled": null,
                    "completedAt": "2026-02-03T00:00:00.000Z"
                }),
            ]),
        )
        .await
        .unwrap();
    let sync = to_json(
        &channel
            .call("syncSettingsFromRecord", args(vec![]))
            .await
            .unwrap(),
    );
    assert_eq!(
        sync,
        json!({
            "onboardingOccupation": "other",
            "proactiveSuggestionsEnabled": false,
            "memoryEnabled": false
        })
    );
    let latest = to_json(&channel.call("getLatestEntry", args(vec![])).await.unwrap());
    assert_eq!(latest["occupation"], Json::Null);
    assert_eq!(latest["memoryEnabled"], Json::Null);

    // Invalid entry input is rejected without modifying the file.
    let before = std::fs::read_to_string(&record_file).unwrap();
    let error = channel
        .call(
            "appendRecord",
            args(vec![
                json!("device-1"),
                json!({ "occupation": "", "interfaceMode": "coding", "memoryEnabled": true, "proactiveSuggestionsEnabled": false, "completedAt": "x" }),
            ]),
        )
        .await
        .unwrap_err();
    assert!(error.message().contains("Invalid onboarding record entry"));
    assert_eq!(std::fs::read_to_string(&record_file).unwrap(), before);
    // `uploadState` in the caller input is overridden to "pending" and `userId` in the
    // input overrides the service userId (upstream `{ userId, ...entry, uploadState }`).
    channel
        .call("appendRecord", args(vec![json!("device-1"), json!({ "userId": "override", "occupation": null, "interfaceMode": null, "memoryEnabled": null, "proactiveSuggestionsEnabled": null, "completedAt": "x", "uploadState": "uploaded" })]))
        .await
        .unwrap();
    let raw = read_json(&record_file);
    let override_entry = raw["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["userId"] == "override")
        .expect("override entry");
    assert_eq!(override_entry["uploadState"], "pending");

    // getRecords returns the whole normalized file.
    let records = to_json(&channel.call("getRecords", args(vec![])).await.unwrap());
    assert_eq!(records["version"], 2);
    assert_eq!(records["deviceMid"], "device-1");
    assert_eq!(records["entries"].as_array().unwrap().len(), 4);

    // Missing deviceMid argument is structured.
    let error = channel
        .call("appendRecord", args(vec![]))
        .await
        .unwrap_err();
    assert_eq!(error.message(), "Missing argument: deviceMid");
    let error = channel.call("nope", args(vec![])).await.unwrap_err();
    assert_eq!(error.message(), "Method not found: nope");

    // clearRecords removes the file (idempotent), then getRecords -> null.
    channel.call("clearRecords", args(vec![])).await.unwrap();
    assert!(!record_file.exists());
    channel.call("clearRecords", args(vec![])).await.unwrap();
    assert!(matches!(
        channel.call("getRecords", args(vec![])).await.unwrap(),
        Value::Null
    ));
}

#[tokio::test]
async fn onboarding_claim_and_v1_migration() {
    let dir = tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let record_file = paths.onboarding_record_file();
    std::fs::create_dir_all(record_file.parent().unwrap()).unwrap();

    // v1 file (no decisions) is normalized to version 2 on read.
    let v1 = json!({
        "version": 1,
        "deviceMid": "device-v1",
        "entries": [{
            "userId": null,
            "occupation": "designer",
            "interfaceMode": "office",
            "memoryEnabled": null,
            "proactiveSuggestionsEnabled": null,
            "completedAt": "2025-12-01T00:00:00.000Z",
            "uploadState": "pending"
        }]
    });
    std::fs::write(&record_file, serde_json::to_string(&v1).unwrap()).unwrap();

    let (user_cell, loader) = user_id_cell(Some("user-claim"));
    let service = Arc::new(OnboardingRecordService::new(
        OnboardingRecordServiceOptions::new(record_file.clone(), loader, no_existing_local_task()),
    ));
    let records = service.get_records().await.unwrap().unwrap();
    assert_eq!(records.version, 2);
    assert!(records.decisions.is_empty());

    // Claim rewrites the anonymous entry to the logged-in user and persists v2.
    service.claim_anonymous_record().await.unwrap();
    let raw = read_json(&record_file);
    assert_eq!(raw["version"], 2);
    assert_eq!(raw["entries"][0]["userId"], "user-claim");
    assert_eq!(raw["decisions"], json!([]));

    // Claim when logged out is a no-op.
    *user_cell.lock().unwrap() = None;
    std::fs::write(&record_file, serde_json::to_string(&v1).unwrap()).unwrap();
    service.claim_anonymous_record().await.unwrap();
    let raw = read_json(&record_file);
    assert_eq!(raw["version"], 1, "no write happened");
    assert_eq!(raw["entries"][0]["userId"], Json::Null);

    // Anonymous decision (dismissed with userId null) can be claimed when no entries exist.
    *user_cell.lock().unwrap() = Some("user-claim-2".to_string());
    let dismissed_only = json!({
        "version": 2,
        "deviceMid": "device-v1",
        "entries": [],
        "decisions": [{
            "userId": null,
            "status": "dismissed",
            "reason": "user_closed",
            "decidedAt": "2025-12-02T00:00:00.000Z"
        }]
    });
    std::fs::write(
        &record_file,
        serde_json::to_string(&dismissed_only).unwrap(),
    )
    .unwrap();
    service.claim_anonymous_record().await.unwrap();
    let raw = read_json(&record_file);
    assert_eq!(raw["decisions"][0]["userId"], "user-claim-2");
    assert!(raw["entries"].as_array().unwrap().is_empty());

    // Corrupt record file behaves as missing for reads, and writes rebuild it.
    std::fs::write(&record_file, "{bad json").unwrap();
    assert!(service.get_records().await.unwrap().is_none());
    assert!(service.should_onboard("device-v1").await.unwrap());
    service.dismiss_onboarding("device-rebuilt").await.unwrap();
    let raw = read_json(&record_file);
    assert_eq!(raw["deviceMid"], "device-rebuilt");
    assert_eq!(raw["version"], 2);

    // getLatestEntry picks the last matching duplicate entry (legacy duplicate files).
    let duplicate = json!({
        "version": 2,
        "deviceMid": "d",
        "entries": [
            { "userId": "u", "occupation": "first", "interfaceMode": null, "memoryEnabled": true, "proactiveSuggestionsEnabled": true, "completedAt": "1", "uploadState": "pending" },
            { "userId": "u", "occupation": "second", "interfaceMode": null, "memoryEnabled": false, "proactiveSuggestionsEnabled": false, "completedAt": "2", "uploadState": "pending" }
        ],
        "decisions": []
    });
    std::fs::write(&record_file, serde_json::to_string(&duplicate).unwrap()).unwrap();
    *user_cell.lock().unwrap() = Some("u".to_string());
    let latest = service.get_latest_entry().await.unwrap().unwrap();
    assert_eq!(latest.occupation.as_deref(), Some("second"));
    // updateRecordPreferences updates the last entry for the user.
    service
        .update_record_preferences(&json!({ "memoryEnabled": true }))
        .await
        .unwrap();
    let raw = read_json(&record_file);
    assert_eq!(raw["entries"][1]["memoryEnabled"], true);
    assert_eq!(
        raw["entries"][0]["memoryEnabled"], true,
        "first duplicate untouched"
    );
    // Unknown user's update is ignored.
    *user_cell.lock().unwrap() = Some("someone-else".to_string());
    let before = std::fs::read_to_string(&record_file).unwrap();
    service
        .update_record_preferences(&json!({ "memoryEnabled": false }))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&record_file).unwrap(), before);
}

#[tokio::test]
async fn onboarding_static_helpers_and_optional_args() {
    let dir = tempdir().unwrap();
    let paths = WitcodePaths::with_base_dir(dir.path());
    let record_file = paths.onboarding_record_file();
    let service = Arc::new(OnboardingRecordService::new(
        OnboardingRecordServiceOptions::new(
            record_file.clone(),
            static_user_id(Some("user-static".to_string())),
            no_existing_local_task(),
        ),
    ));
    // Empty patch to updateRecordPreferences keeps the entry valid.
    service
        .append_record("device", &entry(Some("student"), Some("coding")))
        .await
        .unwrap();
    service.update_record_preferences(&json!({})).await.unwrap();
    // Entry input carrying its own userId overrides the service userId (upstream spread order).
    service
        .append_record(
            "device",
            &json!({
                "userId": "override-user",
                "occupation": "student",
                "interfaceMode": "coding",
                "memoryEnabled": null,
                "proactiveSuggestionsEnabled": null,
                "completedAt": "t"
            }),
        )
        .await
        .unwrap();
    let records = service.get_records().await.unwrap().unwrap();
    assert_eq!(records.entries.len(), 2);
    assert_eq!(records.entries[1].user_id.as_deref(), Some("override-user"));
    // getLatestEntry for user-static still returns its own entry.
    let latest = service.get_latest_entry().await.unwrap().unwrap();
    assert_eq!(latest.user_id.as_deref(), Some("user-static"));
}

// ── Evidence tests ────────────────────────────────────────────────────────────

fn make_session_db(path: &std::path::Path, create_table: bool, insert_row: bool) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let connection = rusqlite::Connection::open(path).unwrap();
    if create_table {
        connection
            .execute_batch("CREATE TABLE session (id TEXT PRIMARY KEY);")
            .unwrap();
    }
    if insert_row {
        connection
            .execute_batch("INSERT INTO session (id) VALUES ('s1');")
            .unwrap();
    }
}

#[tokio::test]
async fn evidence_resolves_session_db_and_detects_rows() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    // No env, no config -> default ~/.witcode/cli/db/db.sqlite.
    let options = ResolveAgentSessionDbPathOptions::new(WitcodeEnv::default(), &home);
    assert_eq!(
        resolve_agent_session_db_path(&options).await.unwrap(),
        Some(
            home.join(".witcode")
                .join("cli")
                .join("db")
                .join("db.sqlite")
        )
    );

    // Env absolute path wins.
    let absolute = dir.path().join("custom").join("db.sqlite");
    let env = WitcodeEnv::from_pairs([(
        "WITCODE_SESSION_DB_PATH",
        absolute.to_string_lossy().into_owned(),
    )]);
    let options = ResolveAgentSessionDbPathOptions::new(env, &home);
    assert_eq!(
        resolve_agent_session_db_path(&options).await.unwrap(),
        Some(absolute.clone())
    );

    // Both env aliases set: WITCODE_SESSION_DB_PATH wins (BTreeMap key order).
    let env = WitcodeEnv::from_pairs([
        ("WITCODE_SESSION_DB", "/from/short"),
        ("WITCODE_SESSION_DB_PATH", "/from/path"),
    ]);
    let options = ResolveAgentSessionDbPathOptions::new(env, &home);
    let resolved = resolve_agent_session_db_path(&options).await.unwrap();
    assert_eq!(resolved, Some(std::path::PathBuf::from("/from/path")));

    // Env `~/` expansion and relative path -> None (cannot mirror).
    let env = WitcodeEnv::from_pairs([("WITCODE_SESSION_DB", "~/.witcode/db.sqlite")]);
    let options = ResolveAgentSessionDbPathOptions::new(env, &home);
    assert_eq!(
        resolve_agent_session_db_path(&options).await.unwrap(),
        Some(home.join(".witcode").join("db.sqlite"))
    );
    let env = WitcodeEnv::from_pairs([("WITCODE_SESSION_DB_PATH", "relative/db.sqlite")]);
    let options = ResolveAgentSessionDbPathOptions::new(env, &home);
    assert_eq!(resolve_agent_session_db_path(&options).await.unwrap(), None);
    let env = WitcodeEnv::from_pairs([("WITCODE_SESSION_DB_PATH", "   ")]);
    let options = ResolveAgentSessionDbPathOptions::new(env, &home);
    assert_eq!(
        resolve_agent_session_db_path(&options).await.unwrap(),
        Some(
            home.join(".witcode")
                .join("cli")
                .join("db")
                .join("db.sqlite")
        )
    );

    // Config file configured path (absolute) and relative path.
    let config_dir = home.join(".witcode").join("cli");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_path = config_dir.join("config.json");
    let configured = dir.path().join("configured.sqlite");
    std::fs::write(
        &config_path,
        serde_json::to_string(
            &json!({ "storage": { "sessionDbPath": format!("  {}  ", configured.display()) } }),
        )
        .unwrap(),
    )
    .unwrap();
    let options = ResolveAgentSessionDbPathOptions::new(WitcodeEnv::default(), &home);
    assert_eq!(
        resolve_agent_session_db_path(&options).await.unwrap(),
        Some(configured.clone())
    );
    std::fs::write(
        &config_path,
        serde_json::to_string(&json!({ "storage": { "sessionDbPath": "rel/db.sqlite" } })).unwrap(),
    )
    .unwrap();
    let options = ResolveAgentSessionDbPathOptions::new(WitcodeEnv::default(), &home);
    assert_eq!(resolve_agent_session_db_path(&options).await.unwrap(), None);
    // Blank configured path falls back to default.
    std::fs::write(
        &config_path,
        serde_json::to_string(&json!({ "storage": { "sessionDbPath": "   " } })).unwrap(),
    )
    .unwrap();
    let options = ResolveAgentSessionDbPathOptions::new(WitcodeEnv::default(), &home);
    assert_eq!(
        resolve_agent_session_db_path(&options).await.unwrap(),
        Some(
            home.join(".witcode")
                .join("cli")
                .join("db")
                .join("db.sqlite")
        )
    );
    // Invalid JSON config is an error (not "no evidence").
    std::fs::write(&config_path, "{broken").unwrap();
    let options = ResolveAgentSessionDbPathOptions::new(WitcodeEnv::default(), &home);
    assert!(resolve_agent_session_db_path(&options).await.is_err());

    // Session row detection.
    let missing_db = dir.path().join("missing.sqlite");
    assert!(!has_any_agent_session_row(&missing_db).unwrap());
    let empty_db = dir.path().join("empty.sqlite");
    make_session_db(&empty_db, false, false);
    assert!(!has_any_agent_session_row(&empty_db).unwrap());
    let no_rows_db = dir.path().join("norows.sqlite");
    make_session_db(&no_rows_db, true, false);
    assert!(!has_any_agent_session_row(&no_rows_db).unwrap());
    let rows_db = dir.path().join("rows.sqlite");
    make_session_db(&rows_db, true, true);
    assert!(has_any_agent_session_row(&rows_db).unwrap());

    // has_dir_entry: missing -> false; empty -> false; non-empty -> true.
    let empty_dir = dir.path().join("empty-dir");
    std::fs::create_dir_all(&empty_dir).unwrap();
    assert!(!has_dir_entry(&empty_dir).unwrap());
    assert!(!has_dir_entry(&dir.path().join("nope")).unwrap());
    std::fs::write(empty_dir.join(".deleted.json"), "[]").unwrap();
    assert!(has_dir_entry(&empty_dir).unwrap());
}

#[tokio::test]
async fn evidence_priority_order_and_error_propagation() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let called = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    // 1) tasks-index non-empty short-circuits everything else.
    {
        let called_for_cb = Arc::clone(&called);
        let has_task = create_has_existing_local_task(ExistingLocalTaskEvidenceOptions {
            list_index_tasks: Arc::new(move || {
                called_for_cb.lock().unwrap().push("index");
                Box::pin(async { Ok(vec![json!({"id": "t1", "deletedAt": 1})]) })
            }),
            has_agent_session_row: Arc::new(move || {
                Box::pin(async { panic!("session probe must not run when index has rows") })
            }),
            resolve_legacy_task_sessions_dir: Arc::new(move || {
                panic!("legacy dir must not resolve when index has rows")
            }),
        });
        assert!(has_task().await.unwrap());
        assert_eq!(*called.lock().unwrap(), vec!["index"]);
    }

    // 2) Empty index -> session row check decides; error propagates.
    {
        let has_task = create_has_existing_local_task(ExistingLocalTaskEvidenceOptions {
            list_index_tasks: Arc::new(|| Box::pin(async { Ok(vec![]) })),
            has_agent_session_row: Arc::new(|| Box::pin(async { Ok(true) })),
            resolve_legacy_task_sessions_dir: Arc::new(move || {
                panic!("legacy dir must not resolve when session row exists")
            }),
        });
        assert!(has_task().await.unwrap());
    }
    {
        let has_task = create_has_existing_local_task(ExistingLocalTaskEvidenceOptions {
            list_index_tasks: Arc::new(|| Box::pin(async { Ok(vec![]) })),
            has_agent_session_row: Arc::new(|| {
                Box::pin(async {
                    Err(witcode_settings::onboarding::evidence::EvidenceError::Io {
                        path: std::path::PathBuf::from("/denied"),
                        message: "permission denied".to_string(),
                    })
                })
            }),
            resolve_legacy_task_sessions_dir: Arc::new(|| std::path::PathBuf::from("/unused")),
        });
        let error = has_task().await.unwrap_err();
        assert!(error.message().contains("permission denied"));
    }

    // 3) Empty index and no session rows -> legacy directory check.
    {
        let sessions_dir_for_cb = sessions_dir.clone();
        let has_task = create_has_existing_local_task(ExistingLocalTaskEvidenceOptions {
            list_index_tasks: Arc::new(|| Box::pin(async { Ok(vec![]) })),
            has_agent_session_row: Arc::new(|| Box::pin(async { Ok(false) })),
            resolve_legacy_task_sessions_dir: Arc::new(move || sessions_dir_for_cb.clone()),
        });
        assert!(!has_task().await.unwrap(), "missing dir -> no evidence");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        assert!(!has_task().await.unwrap(), "empty dir -> no evidence");
        std::fs::write(sessions_dir.join("legacy.json"), "{}").unwrap();
        assert!(has_task().await.unwrap(), "non-empty dir -> evidence");
    }

    // End-to-end evidence helper: agent_session_row_check with configured env/home.
    let home = dir.path().join("evidence-home");
    let db_path = home
        .join(".witcode")
        .join("cli")
        .join("db")
        .join("db.sqlite");
    make_session_db(&db_path, true, true);
    let check = agent_session_row_check(WitcodeEnv::default(), home.clone());
    assert!(check().await.unwrap());
    let check = agent_session_row_check(
        WitcodeEnv::from_pairs([("WITCODE_SESSION_DB_PATH", "relative.sqlite")]),
        home.clone(),
    );
    assert!(!check().await.unwrap(), "unmirrorable path is skipped");
    let check = agent_session_row_check(
        WitcodeEnv::from_pairs([(
            "WITCODE_SESSION_DB_PATH",
            db_path.to_string_lossy().into_owned(),
        )]),
        home,
    );
    assert!(check().await.unwrap());
}
