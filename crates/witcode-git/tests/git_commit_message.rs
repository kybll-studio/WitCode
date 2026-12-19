mod common;

use std::sync::{Arc, Mutex};

use common::*;
use witcode_git::*;
use witcode_rpc::{BoxFuture, Value};

// ── Fakes ───────────────────────────────────────────────────────────────────

struct RecordingGenerator {
    captured: Mutex<Option<GitCommitMessageInput>>,
    call_count: Mutex<usize>,
    response: Result<GitGenerateCommitMessageResult, CommitMessageGenerationError>,
}

impl RecordingGenerator {
    fn success(message: &str) -> Self {
        Self {
            captured: Mutex::new(None),
            call_count: Mutex::new(0),
            response: Ok(GitGenerateCommitMessageResult {
                message: message.to_owned(),
                provider_id: "test-provider".to_owned(),
                model: "test-model".to_owned(),
            }),
        }
    }
}

impl CommitMessageGenerator for RecordingGenerator {
    fn generate<'a>(
        &'a self,
        input: GitCommitMessageInput,
    ) -> BoxFuture<'a, Result<GitGenerateCommitMessageResult, CommitMessageGenerationError>> {
        Box::pin(async move {
            *self.call_count.lock().unwrap() += 1;
            *self.captured.lock().unwrap() = Some(input);
            self.response.clone()
        })
    }
}

struct FakeModelProvider {
    selection: Mutex<Option<CommitMessageModelSelection>>,
    calls: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeModelProvider {
    fn new(selection: Option<CommitMessageModelSelection>) -> Arc<Self> {
        Arc::new(Self {
            selection: Mutex::new(selection),
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl CommitMessageCurrentModelProvider for FakeModelProvider {
    fn read_current_model<'a>(
        &'a self,
        workspace_path: &'a str,
        workspace_identity: Option<&'a str>,
    ) -> BoxFuture<'a, Option<CommitMessageModelSelection>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((
                workspace_path.to_owned(),
                workspace_identity.map(str::to_owned),
            ));
            self.selection.lock().unwrap().clone()
        })
    }
}

struct FakeTextGenerator {
    result: Mutex<Result<String, String>>,
    calls: Mutex<Vec<CommitMessageTextParams>>,
}

impl FakeTextGenerator {
    fn new(result: Result<String, String>) -> Arc<Self> {
        Arc::new(Self {
            result: Mutex::new(result),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn set_result(&self, result: Result<String, String>) {
        *self.result.lock().unwrap() = result;
    }
}

impl CommitMessageTextGenerator for FakeTextGenerator {
    fn generate_text<'a>(
        &'a self,
        params: CommitMessageTextParams,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(params);
            self.result.lock().unwrap().clone()
        })
    }
}

fn selection() -> Option<CommitMessageModelSelection> {
    Some(CommitMessageModelSelection {
        provider_id: "provider-a".to_owned(),
        model_id: "model-b".to_owned(),
        options: None,
    })
}

fn generate_request(repo: &std::path::Path) -> GitGenerateCommitMessageRequest {
    GitGenerateCommitMessageRequest {
        workspace_path: repo.to_string_lossy().into_owned(),
        workspace_identity: None,
        locale: None,
        include_unstaged: None,
        current_session_file_paths: None,
        conversation_context: None,
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn generate_commit_message_requires_generator_and_changes() {
    let temp = TestDir::new("commit-message-requires");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    let workspace = repo.to_string_lossy().into_owned();

    // Default service (no model runtime attached) mirrors upstream createGitService.
    let default_service = setup_git_service(&data);
    let error = default_service
        .generate_commit_message(&generate_request(&repo))
        .await
        .unwrap_err();
    assert_error_message(&error, "Commit message generation is not available.");

    // With an injected generator, a clean worktree fails before invoking the model.
    let generator = Arc::new(RecordingGenerator::success("feat: fake message"));
    let service = setup_git_service_with_options(
        &data,
        GitServiceOptions {
            commit_message_generator: Some(generator.clone()),
            ..GitServiceOptions::default()
        },
    );
    let error = service
        .generate_commit_message(&generate_request(&repo))
        .await
        .unwrap_err();
    assert_error_message(&error, "There are no changes available to commit.");
    assert_eq!(*generator.call_count.lock().unwrap(), 0);

    // Prepare staged + unstaged + untracked changes.
    write_file(&repo, "a.txt", "line1\nchanged\n");
    service
        .stage_paths(&GitPathMutationRequest {
            workspace_path: workspace.clone(),
            paths: vec!["a.txt".to_owned()],
        })
        .await
        .unwrap();
    write_file(&repo, "b.txt", "b modified\n");
    write_file(&repo, "u.txt", "u\n");

    // Session scope filters files to a.txt and b.txt; untracked u.txt is excluded.
    let mut request = generate_request(&repo);
    request.current_session_file_paths = Some(vec![
        repo.join("a.txt").to_string_lossy().into_owned(),
        repo.join("b.txt").to_string_lossy().into_owned(),
    ]);
    let result = service.generate_commit_message(&request).await.unwrap();
    assert_eq!(result.message, "feat: fake message");
    assert_eq!(result.provider_id, "test-provider");
    assert_eq!(result.model, "test-model");
    assert_eq!(*generator.call_count.lock().unwrap(), 1);
    let captured = generator.captured.lock().unwrap().take().unwrap();
    assert_eq!(captured.workspace_path, workspace);
    assert_eq!(captured.branch_name.as_deref(), Some("main"));
    let file_paths: Vec<&str> = captured
        .files
        .iter()
        .map(|file| file.repo_relative_path.as_str())
        .collect();
    assert_eq!(file_paths.len(), 2);
    assert!(file_paths.contains(&"a.txt"));
    assert!(file_paths.contains(&"b.txt"));
    assert!(!file_paths.contains(&"u.txt"));
    let a_file = captured
        .files
        .iter()
        .find(|file| file.repo_relative_path == "a.txt")
        .unwrap();
    assert_eq!(a_file.section, GitChangeSectionId::Staged);
    let b_file = captured
        .files
        .iter()
        .find(|file| file.repo_relative_path == "b.txt")
        .unwrap();
    assert_eq!(b_file.section, GitChangeSectionId::Unstaged);
    let diff_paths: Vec<&str> = captured
        .diffs
        .iter()
        .map(|diff| diff.path.as_str())
        .collect();
    assert_eq!(diff_paths.len(), 2);
    assert!(captured
        .diffs
        .iter()
        .all(|diff| diff.patch.as_deref().is_some_and(|patch| !patch.is_empty())));

    // Session scope limited to the untracked file yields a synthesized patch.
    let mut untracked_only = generate_request(&repo);
    untracked_only.current_session_file_paths =
        Some(vec![repo.join("u.txt").to_string_lossy().into_owned()]);
    service
        .generate_commit_message(&untracked_only)
        .await
        .unwrap();
    let captured = generator.captured.lock().unwrap().take().unwrap();
    assert_eq!(captured.files.len(), 1);
    assert_eq!(captured.files[0].repo_relative_path, "u.txt");
    assert_eq!(captured.files[0].section, GitChangeSectionId::Untracked);
    assert_eq!(captured.diffs.len(), 1);
    assert!(captured.diffs[0].patch.as_deref().unwrap().contains("+u"));

    // include_unstaged=false only exposes staged changes.
    let mut staged_only = generate_request(&repo);
    staged_only.include_unstaged = Some(false);
    service.generate_commit_message(&staged_only).await.unwrap();
    let captured = generator.captured.lock().unwrap().take().unwrap();
    assert_eq!(captured.files.len(), 1);
    assert_eq!(captured.files[0].repo_relative_path, "a.txt");
    assert_eq!(captured.files[0].section, GitChangeSectionId::Staged);
    assert_eq!(captured.diffs.len(), 1);
    assert!(captured.diffs[0]
        .patch
        .as_deref()
        .unwrap()
        .contains("+changed"));
}

#[tokio::test]
async fn builtin_generator_handles_model_prompt_validation_and_errors() {
    let temp = TestDir::new("commit-message-builtin");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    write_file(&repo, "a.txt", "line1\nchanged\n");

    let model_provider = FakeModelProvider::new(selection());
    let text_generator =
        FakeTextGenerator::new(Ok("```text\nfeat(auth): 修复登录流程\n```".to_owned()));
    let generator = Arc::new(GitCommitMessageGenerator::new(
        model_provider.clone(),
        text_generator.clone(),
    ));
    let service = setup_git_service_with_options(
        &data,
        GitServiceOptions {
            commit_message_generator: Some(generator),
            ..GitServiceOptions::default()
        },
    );

    let mut request = generate_request(&repo);
    request.workspace_identity = Some("workspace-identity-1".to_owned());
    request.locale = Some("zh-CN".to_owned());
    request.conversation_context = Some(GitCommitMessageConversationContext {
        session_id: Some("session-1".to_owned()),
        omitted_message_count: Some(0),
        messages: vec![GitCommitMessageConversationMessage {
            role: "user".to_owned(),
            content: "帮我修复登录流程".to_owned(),
        }],
    });

    let result = service.generate_commit_message(&request).await.unwrap();
    assert_eq!(result.message, "feat(auth): 修复登录流程");
    assert_eq!(result.provider_id, "provider-a");
    assert_eq!(result.model, "model-b");

    {
        let model_calls = model_provider.calls.lock().unwrap();
        assert_eq!(model_calls.len(), 1);
        assert_eq!(
            model_calls[0],
            (
                repo.to_string_lossy().into_owned(),
                Some("workspace-identity-1".to_owned())
            )
        );
    }

    {
        let text_calls = text_generator.calls.lock().unwrap();
        assert_eq!(text_calls.len(), 1);
        let params = &text_calls[0];
        assert_eq!(params.workspace_path, repo.to_string_lossy());
        assert_eq!(
            params.workspace_identity.as_deref(),
            Some("workspace-identity-1")
        );
        assert_eq!(params.query_source, COMMIT_MESSAGE_QUERY_SOURCE);
        assert_eq!(params.selection.provider_id, "provider-a");
        assert_eq!(params.selection.model_id, "model-b");
        assert!(params.prompt.contains("Current branch: main"));
        assert!(params.prompt.contains("Current language: Chinese"));
        assert!(params.prompt.contains("- modified a.txt"));
        assert!(params.prompt.contains("+changed"));
        assert!(params.prompt.contains("帮我修复登录流程"));
        assert!(params
            .prompt
            .contains("Write exactly one Git commit message for the workspace changes below."));
    }

    // Invalid model output: error carries structured reason and detail preview.
    text_generator.set_result(Ok("update some stuff".to_owned()));
    let error = service.generate_commit_message(&request).await.unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "GitCommitMessageGenerationError");
    assert_eq!(
        rpc.message,
        "模型没有返回可用的 Conventional Commit 提交消息。"
    );
    assert_eq!(
        rpc.detail,
        Some(Value::String("update some stuff".to_owned()))
    );
    assert_eq!(
        rpc.data,
        Some(Value::Object(vec![(
            "reason".to_owned(),
            Value::String("invalid-output".to_owned())
        )]))
    );

    // Empty model output is a request failure.
    text_generator.set_result(Ok("   \n".to_owned()));
    let error = service.generate_commit_message(&request).await.unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "GitCommitMessageGenerationError");
    assert_eq!(rpc.message, "模型请求失败。");
    assert_eq!(
        rpc.detail,
        Some(Value::String("模型响应缺少文本内容。".to_owned()))
    );
    assert_eq!(
        rpc.data,
        Some(Value::Object(vec![(
            "reason".to_owned(),
            Value::String("request-failed".to_owned())
        )]))
    );

    // Transport / model error propagates as request-failed with the original detail.
    text_generator.set_result(Err("upstream timeout".to_owned()));
    let error = service.generate_commit_message(&request).await.unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "GitCommitMessageGenerationError");
    assert_eq!(rpc.message, "模型请求失败。");
    assert_eq!(
        rpc.detail,
        Some(Value::String("upstream timeout".to_owned()))
    );
    assert_eq!(
        rpc.data,
        Some(Value::Object(vec![(
            "reason".to_owned(),
            Value::String("request-failed".to_owned())
        )]))
    );

    // Default locale falls back to English, and a multi-line body is preserved.
    text_generator.set_result(Ok(
        "fix(git): handle empty status\n\nExplain the fix.".to_owned()
    ));
    let mut english_request = generate_request(&repo);
    english_request.locale = None;
    let result = service
        .generate_commit_message(&english_request)
        .await
        .unwrap();
    assert_eq!(
        result.message,
        "fix(git): handle empty status\n\nExplain the fix."
    );
    let prompt = text_generator
        .calls
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .prompt
        .clone();
    assert!(prompt.contains("Current language: English"));
    assert!(prompt.contains("Current session conversation context:\n(not provided)"));

    // Missing current model selection fails with model-unavailable.
    let missing_model_provider = FakeModelProvider::new(None);
    let text_generator = FakeTextGenerator::new(Ok("feat: never used".to_owned()));
    let missing_generator = Arc::new(GitCommitMessageGenerator::new(
        missing_model_provider,
        text_generator.clone(),
    ));
    let service_without_model = setup_git_service_with_options(
        &data,
        GitServiceOptions {
            commit_message_generator: Some(missing_generator),
            ..GitServiceOptions::default()
        },
    );
    let error = service_without_model
        .generate_commit_message(&generate_request(&repo))
        .await
        .unwrap_err();
    let rpc = error.as_rpc().unwrap();
    assert_eq!(rpc.name, "GitCommitMessageGenerationError");
    assert_eq!(rpc.message, "未读取到当前模型。");
    assert_eq!(rpc.detail, None);
    assert_eq!(
        rpc.data,
        Some(Value::Object(vec![(
            "reason".to_owned(),
            Value::String("model-unavailable".to_owned())
        )]))
    );
    assert!(text_generator.calls.lock().unwrap().is_empty());
}

#[test]
fn validator_and_prompt_helpers_match_conventional_commit_rules() {
    assert_eq!(
        validate_generated_git_commit_message("feat: add git service"),
        Ok("feat: add git service".to_owned())
    );
    assert_eq!(
        validate_generated_git_commit_message("```\nfix!: drop legacy path\n\nbody\n```"),
        Ok("fix!: drop legacy path\n\nbody".to_owned())
    );
    assert_eq!(
        validate_generated_git_commit_message("Commit message: 'docs: quote ok'"),
        Ok("docs: quote ok".to_owned())
    );
    let empty = validate_generated_git_commit_message("   ").unwrap_err();
    assert_eq!(empty.reason, "empty");
    assert_eq!(empty.preview, None);
    let invalid = validate_generated_git_commit_message("not conventional").unwrap_err();
    assert_eq!(invalid.reason, "invalid");
    assert_eq!(invalid.preview.as_deref(), Some("not conventional"));
    let unknown_type =
        validate_generated_git_commit_message("unknown: not an allowed type").unwrap_err();
    assert_eq!(unknown_type.reason, "invalid");
    let missing_colon = validate_generated_git_commit_message("feat missing colon").unwrap_err();
    assert_eq!(missing_colon.reason, "invalid");
    let empty_scope = validate_generated_git_commit_message("feat(): bad scope").unwrap_err();
    assert_eq!(empty_scope.reason, "invalid");
    let too_long = format!("feat: {}", "a".repeat(101));
    assert!(validate_generated_git_commit_message(&too_long).is_err());
    let at_limit = format!("feat: {}", "a".repeat(100));
    assert!(validate_generated_git_commit_message(&at_limit).is_ok());

    let prompt = build_git_commit_message_generation_prompt(
        None,
        None,
        &[],
        &[],
        Some(&GitCommitMessageConversationContext {
            session_id: Some("s".to_owned()),
            omitted_message_count: Some(2),
            messages: vec![GitCommitMessageConversationMessage {
                role: "user".to_owned(),
                content: "short context".to_owned(),
            }],
        }),
    );
    assert!(prompt.contains("Current branch: (detached or unknown)"));
    assert!(prompt.contains("Current language: English"));
    assert!(prompt.contains("- (no file summary available)"));
    assert!(prompt.contains("(diff unavailable; infer only from the changed file summary)"));
    assert!(prompt.contains("short context"));
}

#[tokio::test]
async fn rpc_generate_commit_message_returns_camel_case_and_parses_context() {
    let temp = TestDir::new("commit-message-rpc");
    let data = temp.path().join("data");
    let repo = temp.path().join("repo");
    init_basic_repo(&repo);
    write_file(&repo, "a.txt", "line1\nchanged\n");
    let workspace = repo.to_string_lossy().into_owned();

    let generator = Arc::new(RecordingGenerator::success("feat(rpc): generated"));
    let service = setup_git_service_with_options(
        &data,
        GitServiceOptions {
            commit_message_generator: Some(generator.clone()),
            ..GitServiceOptions::default()
        },
    );
    let harness = Harness::new().await;
    register_git_channel(&harness.server, service);
    let git = harness.channel("git");

    let response = git
        .call(
            "generateCommitMessage",
            call_args(obj(vec![
                ("workspacePath", s(&workspace)),
                ("workspaceIdentity", s("ws-id")),
                ("locale", s("zh-CN")),
                ("includeUnstaged", Value::Bool(true)),
                (
                    "conversationContext",
                    obj(vec![
                        ("sessionId", s("session-rpc")),
                        ("omittedMessageCount", Value::Int(1)),
                        (
                            "messages",
                            Value::Array(vec![obj(vec![
                                ("role", s("user")),
                                ("content", s("请生成提交信息")),
                            ])]),
                        ),
                    ]),
                ),
            ])),
        )
        .await
        .unwrap();
    assert_eq!(get_str(&response, "message"), "feat(rpc): generated");
    assert_eq!(get_str(&response, "providerId"), "test-provider");
    assert_eq!(get_str(&response, "model"), "test-model");
    assert!(response.get("provider_id").is_none());

    let captured = generator.captured.lock().unwrap().take().unwrap();
    assert_eq!(captured.workspace_identity.as_deref(), Some("ws-id"));
    assert_eq!(captured.locale.as_deref(), Some("zh-CN"));
    let context = captured.conversation_context.expect("conversation context");
    assert_eq!(context.session_id.as_deref(), Some("session-rpc"));
    assert_eq!(context.omitted_message_count, Some(1));
    assert_eq!(context.messages.len(), 1);
    assert_eq!(context.messages[0].role, "user");
    assert_eq!(context.messages[0].content, "请生成提交信息");
    let files: Vec<&str> = captured
        .files
        .iter()
        .map(|file| file.repo_relative_path.as_str())
        .collect();
    assert!(files.contains(&"a.txt"));

    // Missing workspacePath is reported as invalid params.
    let error = git
        .call("generateCommitMessage", call_args(obj(vec![])))
        .await
        .unwrap_err();
    let rpc = rpc_error(&error);
    assert_eq!(rpc.name, "Error");
    assert!(rpc
        .message
        .starts_with("Invalid params for generateCommitMessage:"));
}

fn assert_error_message(error: &witcode_rpc::Error, expected: &str) {
    let rpc = rpc_error(error);
    assert_eq!(rpc.name, "Error", "unexpected error: {rpc:?}");
    assert_eq!(rpc.message, expected, "unexpected error: {rpc:?}");
}
