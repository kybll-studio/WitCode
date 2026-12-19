mod common;

use common::*;
use serde_json::{json, Value as Json};
use witcode_assets::util::value_to_json;
use witcode_assets::{
    parse_saved_agent, parse_subagent_markdown, serialize_subagent_markdown,
    validate_and_normalize_config, AgentSummary, ParseSubagentMarkdownInput, SubAgentConfigInput,
    SubagentsService,
};
use witcode_rpc::Value;

fn markdown_with(extra_frontmatter: &str) -> String {
    format!(
        "---\nname: budget-agent\ndescription: Budget test agent\n{extra_frontmatter}\n---\n\nYou are a test agent.\n"
    )
}

fn parse_extra(extra_frontmatter: &str) -> AgentSummary {
    let content = markdown_with(extra_frontmatter);
    let parsed = parse_subagent_markdown(ParseSubagentMarkdownInput {
        content: &content,
        path: "/tmp/budget-agent.md",
        scope: "user",
    });
    assert!(
        parsed.diagnostic.is_none(),
        "unexpected diagnostic: {:?}",
        parsed.diagnostic
    );
    parsed.agent.expect("agent should parse")
}

fn dispatch_params(params: Json) -> Value {
    Value::from(Json::Array(vec![params]))
}

#[test]
fn markdown_frontmatter_parses_max_tokens_and_timeout_ms() {
    let agent = parse_extra("maxTurns: 5\nmaxTokens: 123\ntimeoutMs: 456");
    assert_eq!(agent.max_turns, Some(5));
    assert_eq!(agent.max_tokens, Some(123));
    assert_eq!(agent.timeout_ms, Some(456));

    let json = serde_json::to_value(&agent).unwrap();
    assert_eq!(json["maxTurns"], json!(5));
    assert_eq!(json["maxTokens"], json!(123));
    assert_eq!(json["timeoutMs"], json!(456));
}

#[test]
fn markdown_frontmatter_accepts_snake_case_budget_aliases() {
    let agent = parse_extra("max_tokens: 321\ntimeout_ms: 654");
    assert_eq!(agent.max_tokens, Some(321));
    assert_eq!(agent.timeout_ms, Some(654));

    // camelCase summary serialization regardless of the input spelling.
    let json = serde_json::to_value(&agent).unwrap();
    assert_eq!(json["maxTokens"], json!(321));
    assert_eq!(json["timeoutMs"], json!(654));
    assert!(json.get("max_tokens").is_none());
    assert!(json.get("timeout_ms").is_none());

    // camelCase keys take precedence over snake_case aliases.
    let preferred = parse_extra("maxTokens: 7\nmax_tokens: 9\ntimeoutMs: 11\ntimeout_ms: 13");
    assert_eq!(preferred.max_tokens, Some(7));
    assert_eq!(preferred.timeout_ms, Some(11));
}

#[test]
fn markdown_frontmatter_missing_budget_fields_default_to_none() {
    let agent = parse_extra("maxTurns: 3");
    assert_eq!(agent.max_turns, Some(3));
    assert_eq!(agent.max_tokens, None);
    assert_eq!(agent.timeout_ms, None);

    let json = serde_json::to_value(&agent).unwrap();
    assert_eq!(json["maxTurns"], json!(3));
    assert!(json.get("maxTokens").is_none());
    assert!(json.get("timeoutMs").is_none());
}

#[test]
fn markdown_invalid_budget_values_are_ignored_without_panicking() {
    for raw in [
        "maxTokens: 0",
        "maxTokens: -1",
        "maxTokens: \"12\"",
        "maxTokens: 1.5",
        "maxTokens: true",
        "maxTokens: abc",
        "max_tokens: 0",
        "max_tokens: -2",
    ] {
        let parsed = parse_subagent_markdown(ParseSubagentMarkdownInput {
            content: &markdown_with(raw),
            path: "/tmp/budget-agent.md",
            scope: "user",
        });
        assert!(
            parsed.diagnostic.is_none(),
            "invalid budget value must not create diagnostic: {raw}"
        );
        let agent = parsed.agent.expect("agent should still parse");
        assert_eq!(agent.max_tokens, None, "invalid input accepted: {raw}");
    }

    for raw in [
        "timeoutMs: 0",
        "timeoutMs: -5",
        "timeoutMs: \"50\"",
        "timeoutMs: 2.5",
        "timeoutMs: false",
        "timeout_ms: 0",
        "timeout_ms: -3",
    ] {
        let parsed = parse_subagent_markdown(ParseSubagentMarkdownInput {
            content: &markdown_with(raw),
            path: "/tmp/budget-agent.md",
            scope: "user",
        });
        assert!(
            parsed.diagnostic.is_none(),
            "invalid budget value must not create diagnostic: {raw}"
        );
        let agent = parsed.agent.expect("agent should still parse");
        assert_eq!(agent.timeout_ms, None, "invalid input accepted: {raw}");
    }

    // Invalid and valid fields are handled independently.
    let mixed = parse_extra("maxTokens: 0\ntimeoutMs: 25");
    assert_eq!(mixed.max_tokens, None);
    assert_eq!(mixed.timeout_ms, Some(25));
}

#[test]
fn markdown_serialize_roundtrip_preserves_budget_fields() {
    let input = SubAgentConfigInput {
        name: "round-trip-agent".to_owned(),
        description: "Round trip agent".to_owned(),
        system_prompt: "Do the task.".to_owned(),
        max_turns: Some(4),
        max_tokens: Some(2048),
        timeout_ms: Some(9000),
        ..SubAgentConfigInput::default()
    };
    let normalized = validate_and_normalize_config(&input, true).expect("valid config");
    assert_eq!(normalized.max_tokens, Some(2048));
    assert_eq!(normalized.timeout_ms, Some(9000));

    let summary = normalized.to_agent_summary("/tmp/round-trip-agent.md", "user");
    assert_eq!(summary.max_tokens, Some(2048));
    assert_eq!(summary.timeout_ms, Some(9000));

    let markdown = serialize_subagent_markdown(&normalized);
    assert!(markdown.contains("maxTurns: 4\n"), "markdown: {markdown}");
    assert!(
        markdown.contains("maxTokens: 2048\n"),
        "markdown: {markdown}"
    );
    assert!(
        markdown.contains("timeoutMs: 9000\n"),
        "markdown: {markdown}"
    );

    let saved = parse_saved_agent(&markdown, "/tmp/round-trip-agent.md", "user", None)
        .expect("saved agent parses");
    assert_eq!(saved.max_turns, Some(4));
    assert_eq!(saved.max_tokens, Some(2048));
    assert_eq!(saved.timeout_ms, Some(9000));
    assert_eq!(saved.system_prompt, "Do the task.");

    // Unset budget fields are omitted from the serialized frontmatter.
    let minimal = SubAgentConfigInput {
        name: "minimal-agent".to_owned(),
        description: "Minimal agent".to_owned(),
        system_prompt: "Prompt.".to_owned(),
        ..SubAgentConfigInput::default()
    };
    let minimal = validate_and_normalize_config(&minimal, true).expect("valid config");
    let minimal_markdown = serialize_subagent_markdown(&minimal);
    assert!(!minimal_markdown.contains("maxTokens"));
    assert!(!minimal_markdown.contains("timeoutMs"));
}

#[tokio::test]
async fn json_config_create_update_and_list_expose_budget_fields() {
    let dir = TempDir::new("subagent-budget-config");
    let root = dir.path();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let service = SubagentsService::with_base_dir(root);

    let created = service
        .dispatch(
            "createAgent",
            &dispatch_params(json!({
                "config": {
                    "name": "budget-agent",
                    "description": "Budgeted agent",
                    "systemPrompt": "Budgeted prompt.",
                    "maxTurns": 5,
                    "maxTokens": 1234,
                    "timeoutMs": 5678
                },
                "scope": "user"
            })),
        )
        .await
        .expect("createAgent should accept budget fields");
    let created = value_to_json(&created);
    assert_eq!(created["agent"]["maxTurns"], json!(5));
    assert_eq!(created["agent"]["maxTokens"], json!(1234));
    assert_eq!(created["agent"]["timeoutMs"], json!(5678));

    let agent_file = root.join(".witcode").join("agents").join("budget-agent.md");
    let markdown = std::fs::read_to_string(&agent_file).unwrap();
    assert!(markdown.contains("maxTokens: 1234"), "markdown: {markdown}");
    assert!(markdown.contains("timeoutMs: 5678"), "markdown: {markdown}");

    // allRuntimeScopes list exposes parsed markdown fields on the summary.
    let listed = service
        .dispatch(
            "list",
            &dispatch_params(json!({ "workspacePath": workspace.to_string_lossy() })),
        )
        .await
        .expect("list should succeed");
    let listed = value_to_json(&listed);
    let agents = listed["agents"].as_array().unwrap();
    let listed_budget = agents
        .iter()
        .find(|agent| agent["name"] == json!("budget-agent"))
        .expect("created agent listed");
    assert_eq!(listed_budget["maxTokens"], json!(1234));
    assert_eq!(listed_budget["timeoutMs"], json!(5678));
    let user_agent = listed["userAgents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["name"] == json!("budget-agent"))
        .expect("created agent in userAgents");
    assert_eq!(user_agent["maxTokens"], json!(1234));
    assert_eq!(user_agent["timeoutMs"], json!(5678));

    // Built-in agents have no explicit budget configured and omit the fields.
    for built_in in ["general-purpose", "Explore"] {
        let agent = agents
            .iter()
            .find(|agent| agent["name"] == json!(built_in))
            .unwrap_or_else(|| panic!("{built_in} should be listed"));
        assert!(agent.get("maxTokens").is_none(), "agent: {agent}");
        assert!(agent.get("timeoutMs").is_none(), "agent: {agent}");
    }

    // Updating through the JSON config path keeps the budget fields in sync.
    let updated = service
        .dispatch(
            "updateAgent",
            &dispatch_params(json!({
                "agentId": created["agent"]["id"],
                "oldFilePath": agent_file.to_string_lossy(),
                "config": {
                    "name": "budget-agent",
                    "description": "Budgeted agent",
                    "systemPrompt": "Budgeted prompt.",
                    "maxTurns": 6,
                    "maxTokens": 4321,
                    "timeoutMs": 8765
                },
                "scope": "user"
            })),
        )
        .await
        .expect("updateAgent should accept budget fields");
    let updated = value_to_json(&updated);
    assert_eq!(updated["agent"]["maxTurns"], json!(6));
    assert_eq!(updated["agent"]["maxTokens"], json!(4321));
    assert_eq!(updated["agent"]["timeoutMs"], json!(8765));
    let markdown = std::fs::read_to_string(&agent_file).unwrap();
    assert!(markdown.contains("maxTokens: 4321"), "markdown: {markdown}");
    assert!(markdown.contains("timeoutMs: 8765"), "markdown: {markdown}");

    // Explicit nulls are accepted as "unset".
    let null_created = service
        .dispatch(
            "createAgent",
            &dispatch_params(json!({
                "config": {
                    "name": "null-budget",
                    "description": "Null budget",
                    "systemPrompt": "Prompt.",
                    "maxTokens": null,
                    "timeoutMs": null
                },
                "scope": "user"
            })),
        )
        .await
        .expect("null budget fields should be accepted");
    let null_created = value_to_json(&null_created);
    assert!(null_created["agent"].get("maxTokens").is_none());
    assert!(null_created["agent"].get("timeoutMs").is_none());
}

#[tokio::test]
async fn json_config_rejects_invalid_budget_values_as_invalid_params() {
    let dir = TempDir::new("subagent-budget-invalid");
    let root = dir.path();
    let service = SubagentsService::with_base_dir(root);

    for (field, value) in [
        ("maxTokens", json!(0)),
        ("maxTokens", json!(-1)),
        ("maxTokens", json!("12")),
        ("maxTokens", json!(1.5)),
        ("maxTokens", json!(true)),
        ("timeoutMs", json!(0)),
        ("timeoutMs", json!(-5)),
        ("timeoutMs", json!("50")),
        ("timeoutMs", json!(2.5)),
        ("timeoutMs", json!(false)),
    ] {
        let mut config = json!({
            "name": "bad-budget-agent",
            "description": "Bad budget",
            "systemPrompt": "Prompt."
        });
        config[field] = value.clone();
        let error = service
            .dispatch(
                "createAgent",
                &dispatch_params(json!({ "config": config, "scope": "user" })),
            )
            .await
            .expect_err("invalid budget value must be rejected");
        let message = error_message(&error);
        assert!(
            message.starts_with("Invalid params for createAgent:"),
            "unexpected error for {field}={value}: {message}"
        );
        assert!(
            message.contains(field),
            "error should name {field}: {message}"
        );
        assert!(
            message.contains("positive integer"),
            "error should state the reason: {message}"
        );
    }

    // Existing maxTurns validation is unchanged.
    let error = service
        .dispatch(
            "createAgent",
            &dispatch_params(json!({
                "config": {
                    "name": "bad-turns",
                    "description": "Bad turns",
                    "systemPrompt": "Prompt.",
                    "maxTurns": 0
                },
                "scope": "user"
            })),
        )
        .await
        .expect_err("maxTurns 0 must still be rejected");
    let message = error_message(&error);
    assert!(
        message.contains("Invalid params for createAgent:"),
        "unexpected error: {message}"
    );
    assert!(message.contains("maxTurns"), "unexpected error: {message}");

    assert!(!root
        .join(".witcode")
        .join("agents")
        .join("bad-budget-agent.md")
        .exists());
}
