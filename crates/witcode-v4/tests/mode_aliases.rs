use serde_json::json;
use witcode_v4::command::SwitchableCollaborationMode;
use witcode_v4::constants::normalize_collaboration_mode_alias;

#[test]
fn full_access_aliases_normalize_to_yolo() {
    for alias in [
        "yolo",
        "full-access",
        "full_access",
        "fullAccess",
        "agent-full-access",
        "agent_full_access",
        "bypassPermissions",
        "dontAsk",
        "full-auto",
        " FULL-ACCESS ",
    ] {
        assert_eq!(
            normalize_collaboration_mode_alias(alias),
            Some("yolo"),
            "alias {alias}"
        );
    }
    for alias in ["plan", "read-only", "read_only"] {
        assert_eq!(
            normalize_collaboration_mode_alias(alias),
            Some("plan"),
            "alias {alias}"
        );
    }
    for alias in ["build", "default", "acceptEdits", "autoEdit"] {
        assert_eq!(
            normalize_collaboration_mode_alias(alias),
            Some("build"),
            "alias {alias}"
        );
    }
    assert_eq!(normalize_collaboration_mode_alias("edit"), Some("edit"));
    assert_eq!(
        normalize_collaboration_mode_alias("guarded"),
        Some("guarded")
    );
    assert_eq!(normalize_collaboration_mode_alias("unknown-mode"), None);
}

#[test]
fn switch_collaboration_mode_accepts_full_access_aliases_and_serializes_canonical() {
    for alias in [
        "full-access",
        "full_access",
        "fullAccess",
        "agent-full-access",
        "agent_full_access",
        "bypassPermissions",
        "dontAsk",
    ] {
        let parsed: SwitchableCollaborationMode = serde_json::from_value(json!(alias))
            .unwrap_or_else(|error| {
                panic!("alias {alias} must deserialize: {error}");
            });
        assert_eq!(parsed, SwitchableCollaborationMode::Yolo, "alias {alias}");
        assert_eq!(
            serde_json::to_value(parsed).unwrap(),
            json!("yolo"),
            "alias {alias} must serialize canonically"
        );
    }
}
