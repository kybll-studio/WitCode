//! Isolated test for the process-environment settings reader.
//!
//! Kept in its own integration-test binary because it mutates process
//! environment variables used by `load_proxy_settings_from_env`.

use serde_json::json;
use witcode_settings::proxy::load_proxy_settings_from_env;

#[test]
fn env_loader_reads_persisted_settings_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let desktop_home = root.join("desktop-home");
    let setting_file = desktop_home
        .join(".witcode")
        .join("v2")
        .join("setting.json");
    std::fs::create_dir_all(setting_file.parent().unwrap()).unwrap();
    std::fs::write(
        &setting_file,
        serde_json::to_vec(&json!({
            "httpProxy": "http://127.0.0.1:7890",
            "httpProxyNoProxy": "localhost, 127.0.0.1",
        }))
        .unwrap(),
    )
    .unwrap();
    let empty_data_base = root.join("empty-data-base");
    std::fs::create_dir_all(&empty_data_base).unwrap();

    let previous_desktop = std::env::var_os("WITCODE_DESKTOP_HOME_DIR");
    let previous_data_base = std::env::var_os("WITCODE_DATA_BASE_DIR");
    std::env::set_var("WITCODE_DESKTOP_HOME_DIR", &desktop_home);
    std::env::set_var("WITCODE_DATA_BASE_DIR", &empty_data_base);

    let loaded = load_proxy_settings_from_env();

    match previous_desktop {
        Some(value) => std::env::set_var("WITCODE_DESKTOP_HOME_DIR", value),
        None => std::env::remove_var("WITCODE_DESKTOP_HOME_DIR"),
    }
    match previous_data_base {
        Some(value) => std::env::set_var("WITCODE_DATA_BASE_DIR", value),
        None => std::env::remove_var("WITCODE_DATA_BASE_DIR"),
    }

    let loaded = loaded.expect("settings loader");
    assert_eq!(
        loaded.redacted_proxy_url().as_deref(),
        Some("http://127.0.0.1:7890")
    );
    assert_eq!(loaded.no_proxy(), ["localhost", "127.0.0.1"]);
}
