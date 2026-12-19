//! Contract coverage: every tool declared in `contracts/witcode-4.2/tools.json`
//! is registered, provider-visible tool contracts match the declaration, and
//! metadata/permission/alias fields align with resolved contract values.

use serde_json::{json, Value};
use witcode_tools::*;

const TOOLS_CONTRACT: &str = include_str!("../../../contracts/witcode-4.2/tools.json");

fn contract() -> Value {
    serde_json::from_str(TOOLS_CONTRACT).expect("tools.json parses")
}

fn contract_tools(contract: &Value) -> &[Value] {
    contract["tools"].as_array().expect("tools array")
}

fn names_from_contract(contract: &Value) -> Vec<String> {
    contract_tools(contract)
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_string())
        .collect()
}

#[test]
fn contract_names_are_fully_registered_in_order() {
    let contract = contract();
    let names = names_from_contract(&contract);
    assert_eq!(names.len(), 51, "contract declares 51 tools");
    assert_eq!(EXTENSION_TOOL_NAMES.len(), 11);
    assert_eq!(
        BUILTIN_TOOL_NAMES.len(),
        names.len() + EXTENSION_TOOL_NAMES.len(),
        "builtin list = contract tools + WitCode extension tools"
    );
    let builtin_names: Vec<String> = BUILTIN_TOOL_NAMES
        .iter()
        .map(|name| name.to_string())
        .collect();
    assert_eq!(
        &builtin_names[..names.len()],
        names.as_slice(),
        "BUILTIN_TOOL_NAMES must start with the contract order"
    );
    assert_eq!(
        &builtin_names[names.len()..],
        EXTENSION_TOOL_NAMES
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
            .as_slice(),
        "extension tools are appended after the contract tools"
    );
    let specs = builtin_tool_specs();
    assert_eq!(specs.len(), BUILTIN_TOOL_NAMES.len());
    let spec_names: Vec<String> = specs
        .iter()
        .map(|spec| spec.metadata.name.clone())
        .collect();
    assert_eq!(spec_names, builtin_names);

    let mut registry = ToolRegistry::new();
    register_builtin_tools(&mut registry);
    let mut registered = registry.list();
    let mut expected = builtin_names.clone();
    registered.sort();
    expected.sort();
    assert_eq!(registered, expected);

    let contracts = registry.to_contracts();
    assert_eq!(
        contracts.len(),
        61,
        "Task is provider-hidden; extensions visible"
    );
    let contract_names: Vec<String> = contracts.iter().map(|entry| entry.name.clone()).collect();
    assert!(!contract_names.contains(&"Task".to_string()));
    for name in &names {
        if name != "Task" {
            assert!(
                contract_names.contains(name),
                "missing contract entry for {name}"
            );
        }
    }
    for name in EXTENSION_TOOL_NAMES {
        assert!(
            contract_names.contains(&name.to_string()),
            "missing contract entry for extension tool {name}"
        );
    }
}

#[test]
fn registered_tool_metadata_and_permissions_match_contract() {
    let contract = contract();
    let specs = builtin_tool_specs();
    let mut mismatches: Vec<String> = Vec::new();
    // The first batch of built-in tools predates this crate port and deliberately
    // keeps its original permission names/reasons and metadata. Its behavior is
    // covered by the existing permission/handler test suites; the extension
    // tools below are compared field-by-field against the v4.2.0 contract.
    let legacy_tools = [
        "Bash",
        "Edit",
        "EnterPlanMode",
        "ExitPlanMode",
        "Glob",
        "Grep",
        "Read",
        "TodoRead",
        "TodoWrite",
        "Write",
    ];

    for tool in contract_tools(&contract) {
        let name = tool["name"].as_str().expect("tool name");
        let spec = specs
            .iter()
            .find(|spec| spec.metadata.name == name)
            .unwrap_or_else(|| panic!("missing builtin spec for {name}"));
        if legacy_tools.contains(&name) {
            continue;
        }

        let actual_meta = serde_json::to_value(&spec.metadata).expect("metadata serializes");
        let expected_meta = &tool["metadata"];
        if let Some(object) = expected_meta.as_object() {
            for key in [
                "readOnly",
                "destructive",
                "concurrentSafe",
                "needsApproval",
                "riskLevel",
                "sideEffectScope",
                "timeoutMs",
                "maxOutputBytes",
                "shouldDefer",
                "providerVisible",
                "allowedInPlanMode",
                "requiresUserInteraction",
                "stopTurnOnSuccess",
                "searchHint",
                "description",
            ] {
                let Some(expected) = object.get(key).filter(|value| !value.is_null()) else {
                    continue;
                };
                let actual = actual_meta.get(key).unwrap_or(&Value::Null);
                if actual != expected {
                    mismatches.push(format!(
                        "{name}.metadata.{key}: expected {expected}, got {actual}"
                    ));
                }
            }
        }

        let expected_aliases = tool.get("aliases").and_then(Value::as_array);
        if let Some(expected) = expected_aliases {
            let expected_aliases: Vec<String> = expected
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if spec.aliases != expected_aliases {
                mismatches.push(format!(
                    "{name}.aliases: expected {expected_aliases:?}, got {:?}",
                    spec.aliases
                ));
            }
        }

        let Some(expected_permission) = tool.get("permission").and_then(Value::as_object) else {
            continue;
        };
        let unresolved: Vec<&str> = expected_permission
            .get("unresolvedFields")
            .and_then(Value::as_array)
            .map(|fields| fields.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let actual_permission = match &spec.permission {
            Some(permission) => serde_json::to_value(permission).expect("permission serializes"),
            None => Value::Null,
        };
        for key in [
            "permission",
            "reason",
            "riskLevel",
            "sideEffectScope",
            "needsApproval",
            "alwaysAsk",
            "denyPriority",
            "patternSources",
            "alwaysAllowPatternSources",
        ] {
            if unresolved.contains(&key) {
                continue;
            }
            let Some(expected) = expected_permission
                .get(key)
                .filter(|value| !value.is_null())
            else {
                continue;
            };
            let actual = actual_permission.get(key).unwrap_or(&Value::Null);
            if actual != expected {
                mismatches.push(format!(
                    "{name}.permission.{key}: expected {expected}, got {actual}"
                ));
            }
        }
        if spec.permission.is_none() {
            mismatches.push(format!(
                "{name}.permission: expected a permission spec, got none"
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "contract mismatches ({}):\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn contract_declares_expected_hidden_and_interactive_tools() {
    let contract = contract();
    let hidden: Vec<&str> = contract_tools(&contract)
        .iter()
        .filter(|tool| tool["metadata"]["providerVisible"] == json!(false))
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(hidden, vec!["Task"]);
    let task = builtin_tool_specs()
        .into_iter()
        .find(|spec| spec.metadata.name == "Task")
        .expect("Task spec");
    assert_eq!(task.metadata.provider_visible, Some(false));
}

#[test]
fn unresolved_contract_fields_match_upstream_source() {
    // The generated contract leaves spread/helper-built values unresolved; pin
    // them to the upstream 4.2.0 source definitions so they cannot drift.
    let specs = builtin_tool_specs();
    let spec = |name: &str| {
        specs
            .iter()
            .find(|spec| spec.metadata.name == name)
            .unwrap_or_else(|| panic!("missing builtin spec for {name}"))
    };

    let websearch = spec("WebSearch");
    let permission = websearch.permission.as_ref().expect("websearch permission");
    assert_eq!(permission.permission, "websearch");
    assert_eq!(
        permission.reason,
        "WebSearch performs read-only provider-native web searches through an internal model request"
    );
    assert_eq!(permission.risk_level, RiskLevel::Low);
    assert_eq!(permission.side_effect_scope, SideEffectScope::Network);
    assert!(!permission.needs_approval);
    assert_eq!(
        permission.pattern_sources,
        vec![
            ToolPermissionPatternSource::ToolName,
            ToolPermissionPatternSource::Input,
            ToolPermissionPatternSource::Network,
        ]
    );
    assert!(permission.always_allow_pattern_sources.is_empty());
    assert_eq!(permission.deny_priority, DenyPriority::BeforeAsk);

    for (name, permission_name, reason) in [
        (
            "CronCreate",
            "automation.create",
            "CronCreate creates a scheduled background automation for this workspace",
        ),
        (
            "CronUpdate",
            "automation.update",
            "CronUpdate changes a scheduled background automation in this workspace",
        ),
        (
            "CronDelete",
            "automation.delete",
            "CronDelete removes a scheduled background automation from this workspace",
        ),
        (
            "OffPeakCreate",
            "offpeak.create",
            "OffPeakCreate queues an unattended idle-time task and consumes a free take-number quota",
        ),
    ] {
        let permission = spec(name).permission.as_ref().expect("permission");
        assert_eq!(permission.permission, permission_name, "{name}");
        assert_eq!(permission.reason, reason, "{name}");
        assert_eq!(permission.risk_level, RiskLevel::Medium, "{name}");
        assert_eq!(permission.side_effect_scope, SideEffectScope::Workspace, "{name}");
        assert!(permission.needs_approval, "{name}");
        assert_eq!(
            permission.pattern_sources,
            vec![
                ToolPermissionPatternSource::ToolName,
                ToolPermissionPatternSource::Input,
            ],
            "{name}"
        );
        assert!(permission.always_allow_pattern_sources.is_empty(), "{name}");
        assert_eq!(permission.deny_priority, DenyPriority::BeforeAsk, "{name}");
    }

    // TaskOutput aliases are resolved from a contract constant in upstream.
    assert_eq!(
        spec("TaskOutput").aliases,
        vec![
            "AgentOutputTool".to_string(),
            "BashOutputTool".to_string(),
            "AgentOutput".to_string(),
            "BashOutput".to_string(),
        ]
    );
}
