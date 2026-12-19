//! Tool registry - port of `core/src/tool/registry.ts`.

use crate::tool::spec::ToolSpec;
use crate::types::ToolMetadata;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Provider-visible tool contract projection (upstream `ModelToolContract`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRegistryContract {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    pub read_only: bool,
    pub destructive: bool,
    pub concurrent_safe: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_user_interaction: Option<bool>,
    pub max_output_bytes: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub needs_approval: bool,
    pub side_effect_scope: crate::types::SideEffectScope,
    pub permission: Option<crate::types::ToolPermissionSpec>,
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<ToolSpec>>,
    aliases: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ToolRegistryRegisterOptions {
    pub silent_duplicate_warning: bool,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, entry: Arc<ToolSpec>) {
        self.register_with_options(entry, ToolRegistryRegisterOptions::default());
    }

    pub fn register_with_options(
        &mut self,
        entry: Arc<ToolSpec>,
        options: ToolRegistryRegisterOptions,
    ) {
        let name = entry.metadata.name.clone();
        if self.aliases.contains_key(&name) {
            self.aliases.remove(&name);
            if !options.silent_duplicate_warning {
                eprintln!("Tool {name} replaces alias previously targeting another tool");
            }
        }
        if self.tools.contains_key(&name) && !options.silent_duplicate_warning {
            eprintln!("Tool {name} already registered, overwriting");
        }
        // Drop aliases of the previous tool with the same canonical name.
        self.aliases.retain(|_, target| target != &name);
        self.tools.insert(name.clone(), entry.clone());
        for alias in &entry.aliases {
            if alias == &name || self.tools.contains_key(alias) {
                if !options.silent_duplicate_warning {
                    eprintln!(
                        "Tool alias {alias} conflicts with an existing tool or alias; skipping"
                    );
                }
                continue;
            }
            if let Some(existing_target) = self.aliases.get(alias) {
                if existing_target != &name {
                    if !options.silent_duplicate_warning {
                        eprintln!(
                            "Tool alias {alias} conflicts with an existing tool or alias; skipping"
                        );
                    }
                    continue;
                }
            }
            self.aliases.insert(alias.clone(), name.clone());
        }
    }

    pub fn unregister(&mut self, name: &str) {
        if self.aliases.remove(name).is_some() {
            return;
        }
        self.tools.remove(name);
        self.aliases.retain(|_, target| target != name);
    }

    pub fn get(&self, name: &str) -> Option<Arc<ToolSpec>> {
        let canonical = self.aliases.get(name).map(String::as_str).unwrap_or(name);
        self.tools.get(canonical).cloned()
    }

    pub fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn list(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn get_metadata(&self, name: &str) -> Option<ToolMetadata> {
        self.get(name).map(|entry| entry.metadata.clone())
    }

    pub fn entries(&self) -> Vec<Arc<ToolSpec>> {
        self.tools.values().cloned().collect()
    }

    pub fn to_contracts(&self) -> Vec<ToolRegistryContract> {
        self.tools
            .values()
            .filter(|entry| entry.metadata.provider_visible != Some(false))
            .map(|entry| {
                let meta = &entry.metadata;
                ToolRegistryContract {
                    name: meta.name.clone(),
                    description: entry.model_description(),
                    capability: Some(entry.capability.clone()),
                    input_schema: entry.input_schema.clone(),
                    output_schema: entry.output_schema.clone(),
                    read_only: meta.read_only,
                    destructive: meta.destructive,
                    concurrent_safe: meta.concurrent_safe,
                    requires_user_interaction: meta.requires_user_interaction,
                    max_output_bytes: meta.max_output_bytes,
                    timeout_ms: meta.timeout_ms,
                    needs_approval: meta.needs_approval,
                    side_effect_scope: meta.side_effect_scope,
                    permission: entry.permission.clone(),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ToolError;
    use crate::tool::context::ToolContext;
    use crate::tool::spec::{ToolHandler, ToolSpec, ToolTimeoutPolicy};
    use crate::types::*;
    use async_trait::async_trait;
    use serde_json::json;

    struct Noop;
    #[async_trait]
    impl ToolHandler for Noop {
        async fn handle(&self, input: Value, _context: &ToolContext) -> Result<Value, ToolError> {
            Ok(input)
        }
    }

    fn spec(name: &str, aliases: &[&str], visible: bool) -> Arc<ToolSpec> {
        let metadata = ToolMetadata::new(
            name,
            true,
            false,
            true,
            SideEffectScope::None,
            RiskLevel::Low,
            false,
        );
        let permission = ToolPermissionSpec {
            permission: "read".into(),
            reason: "test".into(),
            risk_level: RiskLevel::Low,
            side_effect_scope: SideEffectScope::None,
            needs_approval: false,
            pattern_sources: vec![],
            always_allow_pattern_sources: vec![],
            deny_priority: DenyPriority::BeforeAsk,
            always_ask: None,
            ask_options: None,
            confirmation_handled_by_tool: None,
        };
        let mut entry = ToolSpec::new(metadata, "test", permission, Arc::new(Noop), json!({}));
        entry.aliases = aliases.iter().map(|s| s.to_string()).collect();
        entry.metadata.provider_visible = Some(visible);
        entry.timeout = ToolTimeoutPolicy::timed(30_000);
        Arc::new(entry)
    }

    #[test]
    fn register_resolves_aliases_and_canonical_priority() {
        let mut registry = ToolRegistry::new();
        registry.register(spec("TaskOutput", &["AgentOutputTool", "BashOutput"], true));
        assert!(registry.has("TaskOutput"));
        assert!(registry.has("AgentOutputTool"));
        assert_eq!(
            registry.get("BashOutput").unwrap().metadata.name,
            "TaskOutput"
        );
        assert_eq!(registry.list(), vec!["TaskOutput"]);

        // Registering a canonical tool with the alias name displaces the alias.
        registry.register(spec("BashOutput", &[], true));
        assert_eq!(
            registry.get("BashOutput").unwrap().metadata.name,
            "BashOutput"
        );
        assert_eq!(
            registry.get("AgentOutputTool").unwrap().metadata.name,
            "TaskOutput"
        );

        // Alias conflicts are skipped, existing identity kept.
        registry.register(spec("Other", &["BashOutput", "AgentOutputTool"], true));
        assert_eq!(
            registry.get("BashOutput").unwrap().metadata.name,
            "BashOutput"
        );
        assert_eq!(
            registry.get("AgentOutputTool").unwrap().metadata.name,
            "TaskOutput"
        );
    }

    #[test]
    fn unregister_alias_only_removes_alias() {
        let mut registry = ToolRegistry::new();
        registry.register(spec("TaskOutput", &["BashOutput"], true));
        registry.unregister("BashOutput");
        assert!(!registry.has("BashOutput"));
        assert!(registry.has("TaskOutput"));
        registry.unregister("TaskOutput");
        assert!(!registry.has("TaskOutput"));
    }

    #[test]
    fn to_contracts_filters_non_provider_visible() {
        let mut registry = ToolRegistry::new();
        registry.register(spec("Read", &[], true));
        registry.register(spec("Agent", &["Task"], false));
        let contracts = registry.to_contracts();
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].name, "Read");
    }
}
