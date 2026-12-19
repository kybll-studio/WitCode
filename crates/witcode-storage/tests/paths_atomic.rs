use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use witcode_storage::atomic_file::{
    acquire_file_lock, append_jsonl_line, atomic_write_json_newline,
    atomic_write_private_text_file, atomic_write_text, backup_corrupt_file, read_file_bytes,
    read_json_object_file_for_update, read_jsonl, update_json_object_file,
    update_json_object_file_locked, with_file_lock, AtomicWriteOptions, FileLockOptions,
};
use witcode_storage::error::StorageError;
use witcode_storage::paths::{
    backup_dir_for_cli_database, backup_dir_for_tasks_database, read_assigned_credentials_file,
    validate_data_base_dir_target_with, workspace_hash, WitcodeEnv, WitcodePaths,
    WITCODE_CREDENTIALS_FILE_ENV, WITCODE_DATA_BASE_DIR_ENV, WITCODE_DESKTOP_HOME_DIR_ENV,
    WITCODE_SESSION_DB_ENV, WITCODE_SESSION_DB_PATH_ENV, WITCODE_WINDOWS_APP_INSTALL_DIR_ENV,
};

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn data_base_dir_priority_and_default_paths() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let env_base = tmp.path().join("env-base");
    let desktop_home = tmp.path().join("desktop-home");

    // Default: HOME when WITCODE_DATA_BASE_DIR is absent/blank.
    let env = WitcodeEnv::from_pairs([
        ("HOME", path_string(&home)),
        (WITCODE_DATA_BASE_DIR_ENV, "   ".to_string()),
    ]);
    let paths = WitcodePaths::from_env_map(env).unwrap();
    assert_eq!(paths.data_base_dir(), home.as_path());
    assert_eq!(paths.data_root_dir(), home.join(".witcode"));
    assert_eq!(paths.app_config_dir(), home.join(".witcode").join("v2"));
    assert_eq!(
        paths.setting_file(),
        home.join(".witcode").join("v2").join("setting.json")
    );
    assert_eq!(
        paths.conversation_workspace_dir(),
        home.join(".witcode").join("workspace").join("default")
    );
    assert_eq!(
        paths.tasks_index_db_path(),
        home.join(".witcode").join("v2").join("tasks-index.sqlite")
    );
    assert_eq!(paths.backup_dir(), home.join(".witcode").join("backup"));
    assert_eq!(
        paths.credentials_file().unwrap(),
        home.join(".witcode").join("v2").join("credentials.json")
    );
    assert_eq!(
        paths.cli_db_file(),
        home.join(".witcode")
            .join("cli")
            .join("db")
            .join("db.sqlite")
    );
    assert_eq!(
        paths.provider_config_file(),
        home.join(".witcode")
            .join("v2")
            .join("provider_config.json")
    );
    assert_eq!(
        paths.extensions_grants_file(),
        home.join(".witcode")
            .join("v2")
            .join("extensions")
            .join("grants.json")
    );
    assert_eq!(
        paths.telemetry_state_file(),
        home.join(".witcode")
            .join("v2")
            .join("telemetry-state.json")
    );

    // WITCODE_DATA_BASE_DIR is trimmed and wins over HOME.
    let env = WitcodeEnv::from_pairs([
        ("HOME", path_string(&home)),
        (
            WITCODE_DATA_BASE_DIR_ENV,
            format!("  {}  ", env_base.display()),
        ),
    ]);
    let mut paths = WitcodePaths::from_env_map(env).unwrap();
    assert_eq!(paths.data_base_dir(), env_base.as_path());
    assert_eq!(
        paths.tasks_index_db_path(),
        env_base
            .join(".witcode")
            .join("v2")
            .join("tasks-index.sqlite")
    );
    assert_eq!(
        paths.cli_storage_root(),
        env_base.join(".witcode").join("cli")
    );

    // setDataBaseDir override wins over env; clearing restores env base.
    let explicit = tmp.path().join("explicit");
    paths.set_data_base_dir(Some(&path_string(&explicit)));
    assert_eq!(paths.data_base_dir(), explicit.as_path());
    paths.set_data_base_dir(Some("  "));
    assert_eq!(paths.data_base_dir(), env_base.as_path());
    paths.set_data_base_dir(None);
    assert_eq!(paths.data_base_dir(), env_base.as_path());

    // Injectable base dir does not require HOME.
    let injected = WitcodePaths::with_base_dir(tmp.path().join("injected"));
    assert_eq!(
        injected.data_base_dir(),
        tmp.path().join("injected").as_path()
    );
    assert_eq!(
        injected.setting_file(),
        tmp.path()
            .join("injected")
            .join(".witcode")
            .join("v2")
            .join("setting.json")
    );

    // Bootstrap and agent home resolution ignore/use different variables.
    let env = WitcodeEnv::from_pairs([
        ("HOME", path_string(&home)),
        ("USERPROFILE", path_string(&tmp.path().join("profile"))),
        (WITCODE_DATA_BASE_DIR_ENV, path_string(&env_base)),
        (WITCODE_DESKTOP_HOME_DIR_ENV, path_string(&desktop_home)),
    ]);
    let paths = WitcodePaths::from_env_map_with_system_home(env, tmp.path().join("sys"));
    assert_eq!(paths.bootstrap_home_dir(), desktop_home.as_path());
    assert_eq!(
        paths.bootstrap_setting_file(),
        desktop_home
            .join(".witcode")
            .join("v2")
            .join("setting.json")
    );
    assert_eq!(paths.agent_user_instructions_home_dir(), home.as_path());
    assert_eq!(
        paths.agent_user_instructions_file(),
        home.join(".witcode").join("AGENTS.md")
    );
}

#[test]
fn credentials_file_and_session_db_resolution() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let env_base = tmp.path().join("base");
    let assigned = tmp.path().join("assigned").join("credentials.json");

    // Assigned absolute credentials file overrides dataBaseDir.
    let env = WitcodeEnv::from_pairs([
        ("HOME", path_string(&home)),
        ("USERPROFILE", path_string(&home)),
        (WITCODE_DATA_BASE_DIR_ENV, path_string(&env_base)),
        (
            WITCODE_CREDENTIALS_FILE_ENV,
            format!(" {} ", assigned.display()),
        ),
    ]);
    let paths = WitcodePaths::from_env_map(env).unwrap();
    assert_eq!(
        paths.assigned_credentials_file().unwrap().as_deref(),
        Some(assigned.as_path())
    );
    assert_eq!(paths.credentials_file().unwrap(), assigned);

    // Relative assigned path is rejected with the upstream message.
    let env = WitcodeEnv::from_pairs([(WITCODE_CREDENTIALS_FILE_ENV, "relative/credentials.json")]);
    let err = read_assigned_credentials_file(&env).unwrap_err();
    assert!(matches!(
        err,
        StorageError::InvalidCredentialsFileEnv { .. }
    ));
    assert!(err
        .to_string()
        .contains("WITCODE_CREDENTIALS_FILE must be an absolute file path"));

    // Blank env value is ignored.
    let env = WitcodeEnv::from_pairs([(WITCODE_CREDENTIALS_FILE_ENV, "   ")]);
    assert_eq!(read_assigned_credentials_file(&env).unwrap(), None);

    // Session db path: default, env override (with tilde), config fallback.
    let env = WitcodeEnv::from_pairs([
        ("HOME", path_string(&home)),
        ("USERPROFILE", path_string(&home)),
        (WITCODE_DATA_BASE_DIR_ENV, path_string(&env_base)),
    ]);
    let paths = WitcodePaths::from_env_map(env).unwrap();
    assert_eq!(
        paths.default_session_db_path(),
        home.join(".witcode")
            .join("cli")
            .join("db")
            .join("db.sqlite")
    );
    assert_eq!(paths.session_db_path(), paths.default_session_db_path());
    assert_eq!(
        paths.session_db_path_with_config(Some("~/cfg/session.sqlite")),
        home.join("cfg").join("session.sqlite")
    );

    let configured = tmp.path().join("configured").join("s.db");
    let env = WitcodeEnv::from_pairs([
        ("HOME", path_string(&home)),
        ("USERPROFILE", path_string(&home)),
        (
            WITCODE_SESSION_DB_PATH_ENV,
            format!("~/override/{}", "x.sqlite"),
        ),
        (WITCODE_SESSION_DB_ENV, path_string(&configured)),
    ]);
    let paths = WitcodePaths::from_env_map(env).unwrap();
    assert_eq!(
        paths.session_db_path_with_config(Some(&path_string(&configured))),
        home.join("override").join("x.sqlite")
    );

    let env = WitcodeEnv::from_pairs([
        ("HOME", path_string(&home)),
        ("USERPROFILE", path_string(&home)),
        (WITCODE_SESSION_DB_ENV, path_string(&configured)),
    ]);
    let paths = WitcodePaths::from_env_map(env).unwrap();
    assert_eq!(
        paths.session_db_path_with_config(Some(&path_string(&tmp.path().join("other.sqlite")))),
        configured
    );

    // Tilde resolution.
    assert_eq!(paths.resolve_user_path("~"), paths.os_home_dir());
    assert_eq!(
        paths.resolve_user_path("~/sub/file"),
        paths.os_home_dir().join("sub").join("file")
    );
}

#[test]
fn windows_data_base_dir_forbidden_install_locations() {
    let env = WitcodeEnv::from_pairs([
        ("ProgramFiles", "C:\\Program Files".to_string()),
        ("ProgramFiles(x86)", "C:\\Program Files (x86)".to_string()),
        (
            "LOCALAPPDATA",
            "C:\\Users\\alice\\AppData\\Local".to_string(),
        ),
        (
            WITCODE_WINDOWS_APP_INSTALL_DIR_ENV,
            "D:\\Apps\\WitCode".to_string(),
        ),
    ]);
    let installer = Path::new("F:\\Installer\\WitCode");
    for forbidden in [
        "C:\\Program Files\\WitCode",
        "C:\\Program Files\\WitCode\\data",
        "c:\\program files\\witcode\\",
        "C:\\Program Files (x86)\\WitCode\\user data",
        "C:\\Users\\alice\\AppData\\Local\\Programs\\WitCode",
        "D:\\Apps\\WitCode",
        "D:\\Apps\\WitCode\\nested",
        "F:\\Installer\\WitCode",
        "F:\\Installer\\WitCode\\sub",
    ] {
        let target = Path::new(forbidden);
        let err =
            validate_data_base_dir_target_with(target, "win32", &env, Some(installer)).unwrap_err();
        assert!(
            matches!(err, StorageError::ForbiddenDataBaseDir { .. }),
            "expected forbidden for {forbidden}, got {err:?}"
        );
        assert_eq!(
            err.code(),
            Some("DATA_BASE_DIR_FORBIDDEN_WINDOWS_INSTALL_DIR")
        );
    }
    // Sibling with shared prefix is not inside.
    assert!(validate_data_base_dir_target_with(
        Path::new("C:\\Program Files\\WitCode2\\data"),
        "win32",
        &env,
        Some(installer)
    )
    .is_ok());
    // Non-Windows platforms skip validation.
    assert!(validate_data_base_dir_target_with(
        Path::new("C:\\Program Files\\WitCode"),
        "linux",
        &env,
        Some(installer)
    )
    .is_ok());
}

#[test]
fn backup_directory_workspace_hash_and_legacy_snapshot_paths() {
    let base = Path::new("/base");
    assert_eq!(
        backup_dir_for_tasks_database(&base.join(".witcode").join("v2").join("tasks-index.sqlite")),
        base.join(".witcode").join("backup")
    );
    assert_eq!(
        backup_dir_for_tasks_database(&base.join("data").join("tasks-index.sqlite")),
        base.join("data").join("backup")
    );
    assert_eq!(
        backup_dir_for_cli_database(
            &base
                .join(".witcode")
                .join("cli")
                .join("db")
                .join("db.sqlite")
        ),
        base.join(".witcode").join("backup")
    );
    assert_eq!(
        backup_dir_for_cli_database(&base.join("custom").join("db.sqlite")),
        base.join("custom").join("backup")
    );

    let paths = WitcodePaths::with_base_dir(base);
    assert_eq!(
        paths.workspace_key("/ws/path", Some("  identity  ")),
        "identity"
    );
    assert_eq!(paths.workspace_key("/ws/path", Some("   ")), "/ws/path");
    assert_eq!(paths.workspace_key("/ws/path", None), "/ws/path");
    let expected_hash = {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(b"identity");
        witcode_storage::hex::encode(&digest)[..12].to_string()
    };
    assert_eq!(
        workspace_hash("/ws/path", Some(" identity ")),
        expected_hash
    );
    let snapshot = paths.legacy_task_session_snapshot_path("/ws/path", "task-9", Some("identity"));
    assert_eq!(
        snapshot,
        base.join(".witcode")
            .join("v2")
            .join("sessions")
            .join(&expected_hash)
            .join("task-9.json")
    );
    let deleted =
        paths.legacy_deleted_task_session_snapshot_path("/ws/path", "task-9", Some("identity"));
    assert_eq!(deleted.file_name().unwrap(), "task-9.deleted.json");
    assert_eq!(
        paths.tasks_index_wal_path(),
        PathBuf::from(format!("{}-wal", paths.tasks_index_db_path().display()))
    );
}

#[test]
fn atomic_json_and_text_writes_are_clean_and_newline_terminated() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("setting.json");
    atomic_write_text(&file, "old", &AtomicWriteOptions::default()).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "old");
    atomic_write_text(&file, "new", &AtomicWriteOptions::default()).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "new");
    // No temporary files left behind.
    let leftovers: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    let json_file = tmp.path().join("credentials.json");
    atomic_write_json_newline(
        &json_file,
        &json!({"b": "2", "a": "1"}),
        &AtomicWriteOptions::default(),
    )
    .unwrap();
    let text = fs::read_to_string(&json_file).unwrap();
    assert!(text.ends_with('\n'));
    assert!(
        text.contains("\n  \"a\": \"1\""),
        "expected 2-space pretty JSON: {text}"
    );
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["a"], "1");
    assert_eq!(parsed["b"], "2");
    assert_eq!(read_file_bytes(&json_file).unwrap(), text.as_bytes());

    // Private write.
    let private = tmp.path().join("private").join("secret.txt");
    atomic_write_private_text_file(&private, "value\n").unwrap();
    assert_eq!(fs::read_to_string(&private).unwrap(), "value\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&private).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn json_object_read_and_update_file_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("setting.json");
    // Missing file -> empty object.
    let map = read_json_object_file_for_update(&file).unwrap();
    assert!(map.is_empty());

    update_json_object_file(&file, |mut map| {
        map.insert("theme".to_string(), Value::String("dark".to_string()));
        map
    })
    .unwrap();
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.ends_with('\n'));
    assert_eq!(
        read_json_object_file_for_update(&file)
            .unwrap()
            .get("theme")
            .unwrap(),
        "dark"
    );

    update_json_object_file_locked(&file, |mut map| {
        map.insert("theme".to_string(), Value::String("light".to_string()));
        map.insert("count".to_string(), Value::from(2));
        Ok(map)
    })
    .unwrap();
    let map = read_json_object_file_for_update(&file).unwrap();
    assert_eq!(map.get("theme").unwrap(), "light");
    assert_eq!(map.get("count").unwrap(), 2);

    fs::write(&file, "{not json").unwrap();
    let err = read_json_object_file_for_update(&file).unwrap_err();
    assert!(matches!(err, StorageError::JsonObjectFileUnreadable { .. }));
    fs::write(&file, "[]").unwrap();
    let err = read_json_object_file_for_update(&file).unwrap_err();
    assert!(matches!(err, StorageError::JsonObjectFileUnreadable { .. }));
}

#[test]
fn backup_corrupt_file_is_content_addressed_and_idempotent() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("credentials.json");
    let content = b"corrupt credentials";
    fs::write(&file, content).unwrap();
    let first = backup_corrupt_file(&file).unwrap();
    let name = first.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("credentials.json.corrupt-"));
    assert!(name.ends_with(".bak"));
    assert_eq!(
        name.len(),
        "credentials.json.corrupt-".len() + 24 + ".bak".len()
    );
    assert_eq!(fs::read(&first).unwrap(), content);
    let second = backup_corrupt_file(&file).unwrap();
    assert_eq!(first, second);
    // Original file untouched.
    assert_eq!(fs::read(&file).unwrap(), content);
}

#[test]
fn directory_file_lock_times_out_while_held_and_recovers_after_release() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("locked.json");
    let guard = acquire_file_lock(&file, &FileLockOptions::default()).unwrap();
    let lock_dir = PathBuf::from(format!("{}.lock", file.display()));
    assert!(lock_dir.is_dir());
    let short = FileLockOptions {
        retry_delays_ms: vec![5],
        ownerless_grace_ms: 5,
        max_wait_ms: 60,
    };
    let err = match acquire_file_lock(&file, &short) {
        Ok(_) => panic!("lock must time out while held"),
        Err(error) => error,
    };
    assert!(matches!(err, StorageError::LockTimeout { .. }));
    assert_eq!(err.code(), Some("WITCODE_FILE_LOCK_TIMEOUT"));
    guard.release();
    assert!(!lock_dir.exists());
    let reacquired = acquire_file_lock(&file, &short).unwrap();
    drop(reacquired);
    assert!(!lock_dir.exists());
    let result: i32 = with_file_lock(&file, || Ok(7)).unwrap();
    assert_eq!(result, 7);
    assert!(!lock_dir.exists());
}

#[test]
fn concurrent_locked_json_updates_do_not_lose_writes() {
    let tmp = TempDir::new().unwrap();
    let file = Arc::new(tmp.path().join("counter.json"));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let file = file.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..5 {
                update_json_object_file_locked(file.as_path(), |mut map| {
                    let current = map.get("count").and_then(Value::as_u64).unwrap_or(0);
                    map.insert("count".to_string(), Value::from(current + 1));
                    Ok(map)
                })
                .unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let map = read_json_object_file_for_update(&file).unwrap();
    assert_eq!(map.get("count").unwrap(), 20);
}

#[test]
fn jsonl_append_and_read_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("events.jsonl");
    assert!(read_jsonl::<Value>(&file).unwrap().is_empty());
    append_jsonl_line(&file, &json!({"type": "begin", "seq": 1})).unwrap();
    append_jsonl_line(&file, &json!({"type": "complete", "seq": 2})).unwrap();
    let text = fs::read_to_string(&file).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(text.ends_with('\n'));
    let values: Vec<Value> = read_jsonl(&file).unwrap();
    assert_eq!(values.len(), 2);
    assert_eq!(values[0]["type"], "begin");
    assert_eq!(values[1]["seq"], 2);
    assert!(values.iter().all(|v| !v.to_string().contains('\n')));
}
