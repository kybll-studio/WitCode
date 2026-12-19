//! Port of `core/src/tool/executor/permission-rules.ts`.

use crate::types::{
    PermissionRuleBehavior, PermissionRuleValue, PermissionRuleset, PermissionUpdate,
};
use std::collections::HashSet;

/// Apply `addRules` permission updates to a ruleset and dedupe by `(toolName, ruleContent)`.
pub fn apply_permission_updates(
    current: &PermissionRuleset,
    updates: &[PermissionUpdate],
) -> PermissionRuleset {
    let mut next = current.clone();
    next.version = Some(1);

    for update in updates {
        let PermissionUpdate::AddRules { behavior, rules } = update;
        let existing = next.rules(*behavior).to_vec();
        let mut combined = existing;
        combined.extend(rules.iter().cloned());
        let deduped = dedupe_permission_rules(combined);
        match behavior {
            PermissionRuleBehavior::Allow => next.allow = Some(deduped),
            PermissionRuleBehavior::Ask => next.ask = Some(deduped),
            PermissionRuleBehavior::Deny => next.deny = Some(deduped),
        }
    }
    next
}

pub fn dedupe_permission_rules(rules: Vec<PermissionRuleValue>) -> Vec<PermissionRuleValue> {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut deduped = Vec::with_capacity(rules.len());
    for rule in rules {
        let key = (
            rule.tool_name.clone(),
            rule.rule_content.clone().unwrap_or_default(),
        );
        if seen.insert(key) {
            deduped.push(rule);
        }
    }
    deduped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_add_rules_and_dedupes() {
        let current = PermissionRuleset::allow(vec![PermissionRuleValue::tool("Read")]);
        let updates = vec![PermissionUpdate::add_rules(
            PermissionRuleBehavior::Allow,
            vec![
                PermissionRuleValue::tool("Read"),
                PermissionRuleValue::tool("Grep"),
                PermissionRuleValue::content("Bash", "git status:*"),
            ],
        )];
        let next = apply_permission_updates(&current, &updates);
        let allow = next.allow.unwrap();
        assert_eq!(allow.len(), 3);
        assert_eq!(allow[0].tool_name, "Read");
        assert_eq!(allow[1].tool_name, "Grep");
        assert_eq!(allow[2].rule_content.as_deref(), Some("git status:*"));
        assert_eq!(next.version, Some(1));
    }

    #[test]
    fn dedupes_rule_content_none_vs_empty_string_distinct() {
        let rules = dedupe_permission_rules(vec![
            PermissionRuleValue {
                tool_name: "Bash".into(),
                rule_content: None,
            },
            PermissionRuleValue {
                tool_name: "Bash".into(),
                rule_content: Some(String::new()),
            },
        ]);
        // Upstream key uses `rule.ruleContent ?? ""`, so None and Some("") collide.
        assert_eq!(rules.len(), 1);
    }
}
