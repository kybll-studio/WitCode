mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value as Json};
use witcode_assets::{register_skills_channel, SkillsService, SkillsServiceOptions};
use witcode_rpc::{ServerChannel, Value};

fn skill_markdown(name: Option<&str>, description: Option<&str>, body: &str) -> String {
    let mut lines = vec!["---".to_owned()];
    if let Some(name) = name {
        lines.push(format!("name: {name}"));
    }
    if let Some(description) = description {
        lines.push(format!("description: {description}"));
    }
    lines.push("---".to_owned());
    lines.push(String::new());
    lines.push(body.to_owned());
    lines.join("\n")
}

fn write_skill(root: &std::path::Path, folder: &str, content: &str) {
    write_text(&root.join(folder).join("SKILL.md"), content);
}

fn find_skill<'a>(listed: &'a Json, name: &str) -> &'a Json {
    listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["name"] == json!(name))
        .unwrap_or_else(|| panic!("skill {name} not found in {listed}"))
}

#[tokio::test]
async fn skills_discovery_frontmatter_enable_prompt_context_and_actions() {
    let dir = TempDir::new("skills");
    let root = dir.path();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    // Workspace skill with block-scalar frontmatter and leaked markdown heading.
    write_skill(
        &workspace,
        ".witcode/skills/demo",
        "---\nname: demo\ndescription: |\n  First line\n  Second line\n\n# Leaked heading\nbody text\n---\nactual body\n",
    );
    // Folder-name fallback when no frontmatter is present.
    write_skill(
        &workspace,
        ".witcode/skills/folder-fallback",
        "Just a body without frontmatter\n",
    );
    // Scan policy excludes content directories and hidden directories except .system.
    write_skill(
        &workspace,
        ".witcode/skills/node_modules/skip",
        &skill_markdown(Some("skipped-node-modules"), Some("skip"), "skip"),
    );
    write_skill(
        &workspace,
        ".witcode/skills/.hidden/skip",
        &skill_markdown(Some("skipped-hidden"), Some("skip"), "skip"),
    );
    write_skill(
        &workspace,
        ".witcode/skills/.system/sys-skill",
        &skill_markdown(Some("system-skill"), Some("system"), "system body"),
    );

    let service = Arc::new(SkillsService::new(
        SkillsServiceOptions::with_base_dir(root).with_desktop_runtime(true),
    ));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_skills_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("skills");

    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let names: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skill| skill["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 3, "listed: {listed}");
    assert!(names.contains(&"demo"));
    assert!(names.contains(&"folder-fallback"));
    assert!(names.contains(&"system-skill"));
    assert!(!names.contains(&"skipped-node-modules"));
    assert!(!names.contains(&"skipped-hidden"));

    let demo = find_skill(&listed, "demo");
    assert_eq!(demo["description"], json!("First line\nSecond line"));
    assert_eq!(
        demo["body"],
        json!("# Leaked heading\nbody text\n\nactual body")
    );
    assert_eq!(demo["scope"], json!("workspace"));
    assert_eq!(demo["enabled"], json!(true));
    let demo_id = demo["id"].as_str().unwrap().to_owned();
    assert!(demo_id.starts_with("glm:workspace:demo:"), "id: {demo_id}");
    assert_eq!(demo_id.rsplit(':').next().unwrap().len(), 12);
    let demo_path = demo["path"].as_str().unwrap().to_owned();
    assert!(
        !demo_path.starts_with("\\\\?\\"),
        "path should use normalized realpath: {demo_path}"
    );
    assert!(demo_path
        .replace('\\', "/")
        .ends_with(".witcode/skills/demo/SKILL.md"));

    let fallback = find_skill(&listed, "folder-fallback");
    assert_eq!(fallback["description"], json!(""));
    assert_eq!(fallback["body"], json!("Just a body without frontmatter"));

    // Description longer than 1024 UTF-16 units is truncated with a diagnostic.
    let long_desc = "a".repeat(1100);
    write_skill(
        &workspace,
        ".witcode/skills/long-desc",
        &format!("---\nname: long-desc\ndescription: {long_desc}\n---\n\nbody\n"),
    );
    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let long_skill = find_skill(&listed, "long-desc");
    assert_eq!(long_skill["description"].as_str().unwrap().len(), 1024);
    assert!(listed["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|diag| {
            diag["code"] == json!("skill_description_too_long")
                && diag["skillName"] == json!("long-desc")
        }));

    // Default runtime (non-desktop) hides user scope.
    let non_desktop = Arc::new(SkillsService::new(
        SkillsServiceOptions::with_base_dir(root).with_desktop_runtime(false),
    ));
    let harness_non_desktop = Harness::new(Duration::from_millis(200)).await;
    register_skills_channel(&harness_non_desktop.server, non_desktop);
    let non_desktop_channel = harness_non_desktop.client.get_channel("skills");
    let listed_non_desktop = call_json(
        &non_desktop_channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    assert_eq!(
        listed_non_desktop["capability"]["userScopeAvailable"],
        json!(false)
    );
    assert_eq!(
        listed_non_desktop["capability"]["userScopeReason"],
        json!("desktop_only")
    );

    // buildPromptContext activates mentioned enabled skills and writes the audit log.
    let context = call_json(
        &channel,
        "buildPromptContext",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "workspaceIdentity": "ws-1",
            "prompt": "Please use $demo and $folder-fallback"
        }),
    )
    .await;
    assert_eq!(
        context["activatedSkillNames"],
        json!(["demo", "folder-fallback"])
    );
    let prompt = context["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("Please use $demo and $folder-fallback\n\n<available_skills>"));
    assert!(prompt.contains(&format!(
        "<activated_skill name=\"demo\" path=\"{demo_path}\">"
    )));
    assert!(prompt.contains("<activated_skill name=\"folder-fallback\""));
    let audit_log = root.join(".witcode").join("v2").join("skills-audit.log");
    let audit_text = std::fs::read_to_string(&audit_log).expect("audit log written");
    let audit: Json = serde_json::from_str(audit_text.lines().next().unwrap()).unwrap();
    assert_eq!(audit["workspaceIdentity"], json!("ws-1"));
    assert_eq!(
        audit["activatedSkillNames"],
        json!(["demo", "folder-fallback"])
    );
    assert!(audit["createdAt"].as_f64().unwrap() > 0.0);

    // Prompt with no mentions stays untouched and activates nothing.
    let stale = call_json(
        &channel,
        "buildPromptContext",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "prompt": "no skill mentioned here"
        }),
    )
    .await;
    assert_eq!(stale["prompt"], json!("no skill mentioned here"));
    assert_eq!(stale["activatedSkillNames"], json!([]));

    // setEnabled(false) persists an override in the CLI config.
    call_void(
        &channel,
        "setEnabled",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "skillId": demo_id,
            "enabled": false
        }),
    )
    .await;
    let cli_config_path = root.join(".witcode").join("cli").join("config.json");
    let config = read_json(&cli_config_path);
    let key = demo["path"].as_str().unwrap().replace('\\', "/");
    assert_eq!(config["skills"][key.as_str()]["enable"], json!(false));

    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    assert_eq!(find_skill(&listed, "demo")["enabled"], json!(false));

    // Disabled skill is not injected into the prompt context.
    let disabled_context = call_json(
        &channel,
        "buildPromptContext",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "prompt": "Use $demo"
        }),
    )
    .await;
    assert_eq!(disabled_context["activatedSkillNames"], json!([]));
    assert_eq!(disabled_context["prompt"], json!("Use $demo"));

    // Re-enabling removes the override and the empty `skills` field.
    call_void(
        &channel,
        "setEnabled",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "skillId": demo_id,
            "enabled": true
        }),
    )
    .await;
    let config = read_json(&cli_config_path);
    assert!(config.get("skills").is_none(), "config: {config}");

    // Unknown skill id is rejected.
    let missing_skill = channel
        .call(
            "setEnabled",
            args(vec![json!({
                "workspacePath": workspace.to_string_lossy(),
                "skillId": "glm:workspace:missing:000000000000",
                "enabled": false
            })]),
        )
        .await
        .expect_err("unknown skill must fail");
    assert!(error_message(&missing_skill).contains("Skill not found"));

    // copyToCommon copies a workspace .agents skill into .witcode/skills.
    let agents_common_source = workspace.join(".agents").join("skills").join("shared");
    write_skill(
        &workspace,
        ".agents/skills/shared",
        &skill_markdown(Some("shared-skill"), Some("from agents"), "shared body"),
    );
    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let shared = find_skill(&listed, "shared-skill").clone();
    let shared_id = shared["id"].as_str().unwrap().to_owned();
    assert!(shared["path"]
        .as_str()
        .unwrap()
        .replace('\\', "/")
        .contains(".agents/skills/shared/SKILL.md"));

    // removeFromCommon rejects a skill outside the common roots.
    let not_common = channel
        .call(
            "removeFromCommon",
            args(vec![json!({
                "workspacePath": workspace.to_string_lossy(),
                "skillId": shared_id
            })]),
        )
        .await
        .expect_err("skill outside common root must be rejected");
    assert!(error_message(&not_common).contains("不在通用目录中"));
    assert!(agents_common_source.join("SKILL.md").is_file());

    let copied = call_json(
        &channel,
        "copyToCommon",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "skillId": shared_id
        }),
    )
    .await;
    let copied_path = workspace
        .join(".witcode")
        .join("skills")
        .join("shared")
        .join("SKILL.md");
    assert_eq!(
        copied["newPath"].as_str().unwrap().replace('\\', "/"),
        copied_path.to_string_lossy().replace('\\', "/")
    );
    assert!(copied_path.is_file());

    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let common_skill = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| {
            skill["name"] == json!("shared-skill")
                && skill["path"]
                    .as_str()
                    .unwrap()
                    .replace('\\', "/")
                    .contains(".witcode/skills/shared/SKILL.md")
        })
        .expect("common copy listed")
        .clone();
    let common_id = common_skill["id"].as_str().unwrap().to_owned();
    call_void(
        &channel,
        "removeFromCommon",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "skillId": common_id
        }),
    )
    .await;
    assert!(!workspace
        .join(".witcode")
        .join("skills")
        .join("shared")
        .exists());
    assert!(agents_common_source.join("SKILL.md").is_file());

    // deleteSkill removes a local skill directory but rejects path escapes.
    let outside = root.join("outside-skill");
    write_text(&outside.join("SKILL.md"), "outside");
    for bad_id in [
        "../outside-skill/SKILL.md",
        "glm:workspace:../outside-skill:000000000000",
        "../../outside",
    ] {
        let error = channel
            .call(
                "deleteSkill",
                args(vec![json!({
                    "workspacePath": workspace.to_string_lossy(),
                    "skillId": bad_id
                })]),
            )
            .await
            .expect_err("escape skill id must be rejected");
        assert!(!error_message(&error).is_empty());
    }
    assert!(outside.join("SKILL.md").is_file());

    call_void(
        &channel,
        "deleteSkill",
        json!({
            "workspacePath": workspace.to_string_lossy(),
            "skillId": demo_id
        }),
    )
    .await;
    assert!(!workspace
        .join(".witcode")
        .join("skills")
        .join("demo")
        .exists());

    // Unknown method / event.
    let unknown = channel
        .call("unknownMethod", args(vec![]))
        .await
        .expect_err("unknown method must fail");
    assert_eq!(error_message(&unknown), "Method not found: unknownMethod");
    let mut subscription = channel
        .listen("onSkillsChanged", args(vec![]))
        .await
        .expect("listen enqueues");
    assert!(subscription.recv().await.is_none());
    let event_error = ServerChannel::<String>::listen(
        service.as_ref(),
        Arc::new("ctx".to_owned()),
        "onSkillsChanged",
        Value::Undefined,
        Arc::new(|_| {}),
    )
    .err()
    .expect("unknown event errors");
    assert_eq!(
        error_message(&event_error),
        "Event not found: onSkillsChanged"
    );
}

#[tokio::test]
async fn skills_user_scope_precedence_and_ancestor_worktree_discovery() {
    let dir = TempDir::new("skills-user");
    let root = dir.path();
    let user_witcode_root = root.join(".witcode").join("skills");
    let user_agents_root = root.join(".agents").join("skills");
    write_skill(
        &user_witcode_root,
        "shared",
        &skill_markdown(Some("shared"), Some("witcode wins"), "witcode body"),
    );
    write_skill(
        &user_agents_root,
        "shared",
        &skill_markdown(Some("shared"), Some("agents copy"), "agents body"),
    );
    write_skill(
        &user_witcode_root,
        "z-only",
        &skill_markdown(Some("Unique"), Some("user witcode"), "unique body"),
    );
    write_skill(
        &user_agents_root,
        "a-name-clash",
        &skill_markdown(
            Some("unique"),
            Some("agents shadowed by name"),
            "shadow body",
        ),
    );
    write_skill(
        &user_agents_root,
        "agents-only",
        &skill_markdown(Some("agents-only"), Some("from agents"), "agents only body"),
    );

    let service = Arc::new(SkillsService::new(
        SkillsServiceOptions::with_base_dir(root).with_desktop_runtime(true),
    ));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_skills_channel(&harness.server, service);
    let channel = harness.client.get_channel("skills");

    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": root.to_string_lossy() }),
    )
    .await;
    let user_skills: Vec<&Json> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|skill| skill["scope"] == json!("user"))
        .collect();
    let shared_matches: Vec<&&Json> = user_skills
        .iter()
        .filter(|skill| skill["name"] == json!("shared"))
        .collect();
    assert_eq!(
        shared_matches.len(),
        1,
        "agents copy should be shadowed by folder"
    );
    assert_eq!(shared_matches[0]["description"], json!("witcode wins"));
    let unique_matches: Vec<&&Json> = user_skills
        .iter()
        .filter(|skill| skill["name"] == json!("Unique"))
        .collect();
    assert_eq!(
        unique_matches.len(),
        1,
        "agents copy shadowed by frontmatter name"
    );
    assert_eq!(unique_matches[0]["description"], json!("user witcode"));
    assert!(
        !user_skills
            .iter()
            .any(|skill| skill["description"] == json!("agents shadowed by name")),
        "agents skill with matching frontmatter name must be shadowed"
    );
    assert!(user_skills
        .iter()
        .any(|skill| skill["name"] == json!("agents-only")));

    // Ancestor workspace roots up to the .git worktree root.
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let nested_workspace = repo.join("packages").join("app");
    std::fs::create_dir_all(&nested_workspace).unwrap();
    write_skill(
        &nested_workspace,
        ".witcode/skills/leaf",
        &skill_markdown(Some("leaf-skill"), Some("leaf"), "leaf body"),
    );
    write_skill(
        &repo,
        ".witcode/skills/root",
        &skill_markdown(Some("root-skill"), Some("root"), "root body"),
    );
    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": nested_workspace.to_string_lossy() }),
    )
    .await;
    let workspace_names: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|skill| skill["scope"] == json!("workspace"))
        .map(|skill| skill["name"].as_str().unwrap())
        .collect();
    assert!(workspace_names.contains(&"leaf-skill"), "listed: {listed}");
    assert!(workspace_names.contains(&"root-skill"), "listed: {listed}");
}

#[tokio::test]
async fn skills_plugin_discovery_from_inline_plugin_dir() {
    let dir = TempDir::new("skills-plugin");
    let root = dir.path();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let plugin_root = root.join("plugin");
    std::fs::create_dir_all(plugin_root.join(".witcode-plugin")).unwrap();
    write_text(
        &plugin_root.join(".witcode-plugin").join("plugin.json"),
        r#"{"name":"demo-skills"}"#,
    );
    write_skill(
        &plugin_root,
        "skills/demo-skill",
        &skill_markdown(Some("demo-skill"), Some("Plugin skill"), "plugin body"),
    );
    write_text(
        &root.join(".witcode").join("cli").join("config.json"),
        &json!({ "plugins": { "dirs": [plugin_root.to_string_lossy()] } }).to_string(),
    );

    let service = Arc::new(SkillsService::with_base_dir(root));
    let harness = Harness::new(Duration::from_millis(200)).await;
    register_skills_channel(&harness.server, Arc::clone(&service));
    let channel = harness.client.get_channel("skills");

    let listed = call_json(
        &channel,
        "list",
        json!({ "workspacePath": workspace.to_string_lossy() }),
    )
    .await;
    let skill = find_skill(&listed, "demo-skill");
    assert_eq!(skill["scope"], json!("plugin"));
    assert_eq!(skill["pluginName"], json!("demo-skills"));
    assert_eq!(skill["pluginId"], json!("demo-skills@inline"));
    assert_eq!(skill["description"], json!("Plugin skill"));
    assert_eq!(skill["body"], json!("plugin body"));
    assert!(skill["id"]
        .as_str()
        .unwrap()
        .starts_with("glm:plugin:demo-skill:"));
}
