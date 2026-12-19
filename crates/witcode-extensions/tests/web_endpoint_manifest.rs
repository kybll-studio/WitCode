//! Verifies the repository's first-party read-only `web-endpoint` plugin manifest is
//! discoverable through the 4.2 loader lookup order and accepted by the extension schema.

use std::path::{Path, PathBuf};

use serde_json::json;
use witcode_extensions::extension_manifest::{
    resolve_plugin_manifest, PluginSourceInfo, StaticExtension,
};
use witcode_extensions::plugin_scan::{read_plugin_manifest, PLUGIN_MANIFEST_PATHS};

fn web_endpoint_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("plugins")
        .join("web-endpoint")
}

#[test]
fn repository_web_endpoint_manifest_is_discoverable_and_strictly_read_only() {
    let root = web_endpoint_root();
    let expected_path = root.join(".witcode-plugin").join("plugin.json");
    let (manifest_path, parsed) = read_plugin_manifest(&root).expect("read plugin manifest");
    assert_eq!(manifest_path, expected_path);
    assert_eq!(PLUGIN_MANIFEST_PATHS[0], ".witcode-plugin/plugin.json");
    assert_eq!(parsed.name, "web-endpoint");
    assert_eq!(parsed.version.as_deref(), Some("0.1.0"));
    assert!(!root.join("plugin.json").exists());

    let raw = parsed.raw.clone();
    let endpoint = &raw["extension"]["contributes"]["web_endpoint"];
    assert_eq!(endpoint["id"], json!("web-endpoint.share"));
    assert_eq!(endpoint["slot"], json!("main.web.readonly"));
    assert_eq!(endpoint["endpoint"], json!("/share"));
    assert_eq!(endpoint["cardinality"], json!("one"));
    assert_eq!(endpoint["scope"], json!("session"));
    assert_eq!(endpoint["readOnly"], json!(true));
    assert!(raw["extension"].get("main").is_none());
    assert_eq!(raw["extension"]["engines"]["witcode"], json!("^1.4.0"));
    assert!(raw["extension"]["engines"].get("zcode").is_none());
    assert_eq!(raw["extension"]["grants"], json!(["sessions.read"]));

    let source = PluginSourceInfo {
        plugin_id: "web-endpoint@inline".to_owned(),
        name: parsed.name.clone(),
        version: parsed.version.clone(),
        root_path: root.to_string_lossy().into_owned(),
        data_path: None,
    };
    let (plugin, declaration) = resolve_plugin_manifest(&source, Some(&raw));
    assert!(
        plugin.problems.is_empty(),
        "problems: {:?}",
        plugin.problems
    );
    match &plugin.extension {
        Some(StaticExtension::Ok { main, grants, .. }) => {
            assert!(main.is_none());
            assert_eq!(grants, &["sessions.read".to_owned()]);
        }
        other => panic!("expected ok extension, got {other:?}"),
    }
    let declaration: witcode_extensions::ExtensionDeclaration =
        declaration.expect("read-only extension declaration");
    assert!(declaration.main.is_none());
    assert_eq!(declaration.grants, vec!["sessions.read".to_owned()]);
}
