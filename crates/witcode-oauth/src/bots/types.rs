//! Shared bot types, config/state normalization and message templates.
//!
//! Mirrors the upstream `packages/shared/src/bots.ts`,
//! `packages/services/src/bots/config.ts` and `botConfigHelpers.ts` rules.

use serde_json::{json, Map, Value as Json};
use uuid::Uuid;

pub const BOTS_CONFIG_FILE: &str = "bot-config.v3.json";
pub const BOTS_LEGACY_CONFIG_FILE: &str = "bot-config.json";
pub const BOTS_LEGACY_STATE_FILE: &str = "bot-state.json";
pub const BOTS_V2_STATE_FILE: &str = "bot-state.v2.json";
pub const BOTS_STATE_FILE: &str = "bot-state.v3.json";
pub const ALL_BOT_WORKSPACES: &str = "*";
pub const BOT_BIND_CODE_TTL_MS: i64 = 30_000;
pub const PROTOCOL_ATTACHMENT_MAX_BYTES: usize = 20 * 1024 * 1024;

pub const SUPPORTED_BOT_PROVIDERS: [&str; 5] = ["telegram", "webhook", "feishu", "lark", "weixin"];
pub const RESERVED_BOT_PROVIDERS: [&str; 2] = ["discord", "wecom"];

pub fn is_feishu_provider(provider: &str) -> bool {
    provider == "feishu" || provider == "lark"
}

pub fn is_reserved_provider(provider: &str) -> bool {
    RESERVED_BOT_PROVIDERS.contains(&provider)
}

pub fn build_bot_credential_key(bot_id: &str) -> String {
    format!("bot:{bot_id}:credential")
}

pub fn build_bot_webhook_secret_key(bot_id: &str) -> String {
    format!("bot:{bot_id}:webhook-secret")
}

pub fn get_workspace_key(workspace_path: &str, workspace_identity: Option<&str>) -> String {
    workspace_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(workspace_path)
        .to_owned()
}

pub fn get_workspace_label(workspace_path: &str) -> String {
    workspace_path
        .rsplit(['\\', '/'])
        .find(|part| !part.is_empty())
        .unwrap_or(workspace_path)
        .to_owned()
}

/// Mirrors `getBotConversationKey`: private conversations use the bot id,
/// group conversations use `["botId","chatId"]` or
/// `["botId","chatId","threadId"]` JSON array strings.
pub fn get_bot_conversation_key(
    bot_id: &str,
    chat_type: &str,
    chat_id: Option<&str>,
    thread_id: Option<&str>,
    conversation_thread_id: Option<Option<&str>>,
) -> Result<String, String> {
    if chat_type == "private" {
        return Ok(bot_id.to_owned());
    }
    let chat_id = chat_id.map(str::trim).filter(|value| !value.is_empty());
    let Some(chat_id) = chat_id else {
        return Err("Group chat ID is required".to_owned());
    };
    let effective_thread = match conversation_thread_id {
        Some(explicit) => explicit.map(str::trim).filter(|value| !value.is_empty()),
        None => thread_id.map(str::trim).filter(|value| !value.is_empty()),
    };
    Ok(match effective_thread {
        Some(thread) => json!([bot_id, chat_id, thread]).to_string(),
        None => json!([bot_id, chat_id]).to_string(),
    })
}

/// Key helper that accepts actor-like JSON objects.
pub fn conversation_key_from_actor(actor: &Json) -> Result<String, String> {
    let bot_id = actor_str(actor, "botId").unwrap_or_default();
    let chat_type = actor_str(actor, "chatType").unwrap_or_else(|| "private".to_owned());
    let chat_id = actor_str(actor, "chatId");
    let thread_id = actor_str(actor, "threadId");
    let conversation_thread_id = match actor.get("conversationThreadId") {
        Some(Json::Null) => Some(None),
        Some(Json::String(text)) => Some(Some(text.as_str())),
        _ => None,
    };
    if chat_type == "private" {
        return Ok(bot_id);
    }
    let explicit = conversation_thread_id.as_ref().copied();
    get_bot_conversation_key(
        &bot_id,
        &chat_type,
        chat_id.as_deref(),
        thread_id.as_deref(),
        explicit,
    )
}

pub fn actor_str(value: &Json, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

pub fn actor_raw_str<'a>(value: &'a Json, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Json::as_str)
}

pub fn is_record(value: &Json) -> bool {
    value.is_object()
}

pub fn normalize_allowed_workspaces(values: &[String]) -> Vec<String> {
    let mut ids: Vec<String> = values
        .iter()
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
        .collect();
    if ids.is_empty() || ids.iter().any(|item| item == ALL_BOT_WORKSPACES) {
        return vec![ALL_BOT_WORKSPACES.to_owned()];
    }
    // Deduplicate preserving order.
    let mut seen = std::collections::HashSet::new();
    ids.retain(|item| seen.insert(item.clone()));
    ids
}

pub fn is_workspace_allowed(workspace_id: &str, allowed: &[String]) -> bool {
    allowed.is_empty()
        || allowed.iter().any(|item| item == ALL_BOT_WORKSPACES)
        || allowed.iter().any(|item| item == workspace_id)
}

pub fn default_allowed_commands() -> Map<String, Json> {
    let mut map = Map::new();
    for key in ["status", "new"] {
        map.insert(key.to_owned(), Json::Bool(true));
    }
    map.insert("workspace".to_owned(), Json::Bool(true));
    map.insert("model".to_owned(), Json::Bool(true));
    map.insert("mode".to_owned(), Json::Bool(true));
    map.insert("thoughtLevel".to_owned(), Json::Bool(true));
    map.insert("reply".to_owned(), Json::Bool(true));
    map
}

pub fn normalize_command_policy(commands: Option<&Json>) -> Json {
    let mut result = default_allowed_commands();
    if let Some(Json::Object(input)) = commands {
        // The legacy `cli` field is intentionally dropped.
        for key in [
            "status",
            "new",
            "workspace",
            "model",
            "mode",
            "thoughtLevel",
            "sandboxMode",
            "approvalPolicy",
            "reply",
        ] {
            if let Some(value) = input.get(key) {
                if let Some(boolean) = value.as_bool() {
                    result.insert(key.to_owned(), Json::Bool(boolean));
                }
            }
        }
    }
    Json::Object(result)
}

pub fn normalize_model_selection(value: &Json) -> Option<Json> {
    let object = value.as_object()?;
    let provider_id = object.get("providerId")?.as_str()?.trim();
    let model_id = object.get("modelId")?.as_str()?.trim();
    if provider_id.is_empty() || model_id.is_empty() {
        return None;
    }
    let mut selection = Map::new();
    selection.insert(
        "providerId".to_owned(),
        Json::String(provider_id.to_owned()),
    );
    selection.insert("modelId".to_owned(), Json::String(model_id.to_owned()));
    if let Some(options) = object.get("options").and_then(Json::as_object) {
        let mut normalized_options = Map::new();
        if let Some(level) = options
            .get("reasoningLevel")
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|level| !level.is_empty())
        {
            normalized_options.insert("reasoningLevel".to_owned(), Json::String(level.to_owned()));
        }
        selection.insert("options".to_owned(), Json::Object(normalized_options));
    }
    Some(Json::Object(selection))
}

pub fn normalize_current_options(options: Option<&Json>) -> Json {
    let mut result = Map::new();
    if let Some(Json::Object(input)) = options {
        if let Some(selection) = input
            .get("modelSelection")
            .and_then(normalize_model_selection)
        {
            result.insert("modelSelection".to_owned(), selection);
        }
        for key in ["mode", "sandboxMode", "approvalPolicy"] {
            if let Some(value) = input.get(key).and_then(Json::as_str) {
                if !value.is_empty() {
                    result.insert(key.to_owned(), Json::String(value.to_owned()));
                }
            }
        }
    }
    Json::Object(result)
}

pub fn normalize_reply_mode(provider: &str, reply_mode: Option<&str>) -> String {
    if is_feishu_provider(provider) {
        return "streaming_card".to_owned();
    }
    let candidate = reply_mode.unwrap_or("assistant_changes");
    match candidate {
        "assistant_changes" | "assistant_toolcalls_changes" | "summary_changes" => {
            candidate.to_owned()
        }
        _ => "assistant_changes".to_owned(),
    }
}

/// Normalizes a bot config JSON object. Unknown/extra fields are preserved.
pub fn normalize_bot_config(bot: &Json) -> Json {
    let Some(input) = bot.as_object() else {
        return bot.clone();
    };
    let mut output = input.clone();
    let provider = output
        .get("provider")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();

    let allowed_workspaces = output
        .get("allowedWorkspaces")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Json::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    output.insert(
        "allowedWorkspaces".to_owned(),
        json!(normalize_allowed_workspaces(&allowed_workspaces)),
    );
    let commands = output.get("allowedCommands").and_then(|value| {
        if value.is_object() {
            Some(value.clone())
        } else {
            None
        }
    });
    output.insert(
        "allowedCommands".to_owned(),
        normalize_command_policy(commands.as_ref()),
    );
    output.insert(
        "currentOptions".to_owned(),
        normalize_current_options(output.get("currentOptions")),
    );
    let reply_mode = output.get("replyMode").and_then(Json::as_str);
    output.insert(
        "replyMode".to_owned(),
        Json::String(normalize_reply_mode(&provider, reply_mode)),
    );
    if provider == "weixin" {
        output.remove("webhookUrl");
    }
    Json::Object(output)
}

pub fn normalize_config(config: &Json) -> Json {
    let bots = config
        .get("bots")
        .and_then(Json::as_array)
        .map(|items| items.iter().map(normalize_bot_config).collect::<Vec<_>>())
        .unwrap_or_default();
    json!({ "version": 3, "bots": bots })
}

pub fn find_bot<'a>(config: &'a Json, bot_id: &str) -> Option<&'a Json> {
    config
        .get("bots")
        .and_then(Json::as_array)
        .and_then(|bots| {
            bots.iter()
                .find(|bot| actor_str(bot, "id").as_deref() == Some(bot_id))
        })
}

pub fn validate_bot_config(config: &Json, candidate: &Json) -> Result<(), String> {
    let id = actor_str(candidate, "id").unwrap_or_default();
    if id.is_empty() {
        return Err("Bot id is required.".to_owned());
    }
    let provider = candidate
        .get("provider")
        .and_then(Json::as_str)
        .unwrap_or("");
    let enabled = candidate
        .get("enabled")
        .and_then(Json::as_bool)
        .unwrap_or(false);
    let bots = config
        .get("bots")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let provider_user_id = actor_str(candidate, "providerUserId");
    let credential_ref = actor_str(candidate, "credentialRef");
    let polls = provider == "telegram" || provider == "feishu" || provider == "lark";
    for other in &bots {
        if actor_str(other, "id").as_deref() == Some(id.as_str()) {
            continue;
        }
        if !other
            .get("enabled")
            .and_then(Json::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let other_provider = other.get("provider").and_then(Json::as_str).unwrap_or("");
        if enabled {
            if let (Some(user_id), Some(other_user)) = (
                provider_user_id.as_deref(),
                actor_str(other, "providerUserId"),
            ) {
                if other_provider == provider && other_user == user_id {
                    return Err("An enabled bot with this provider user already exists.".to_owned());
                }
            }
            if polls {
                if let (Some(cred), Some(other_cred)) =
                    (credential_ref.as_deref(), actor_str(other, "credentialRef"))
                {
                    if other_provider == provider && other_cred == cred {
                        return Err(
                            "Enabled polling bots cannot share the same credential.".to_owned()
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn default_config() -> Json {
    json!({ "version": 3, "bots": [] })
}

pub fn default_state() -> Json {
    json!({ "version": 3, "bots": {} })
}

pub fn default_workspace_refs_from_context(context: &Json) -> Json {
    let workspace_path = context
        .get("workspacePath")
        .and_then(Json::as_str)
        .unwrap_or("");
    let identity = context
        .get("workspaceIdentity")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let id = identity.unwrap_or(workspace_path).to_owned();
    let label = get_workspace_label(workspace_path);
    let mut object = Map::new();
    object.insert("id".to_owned(), Json::String(id));
    object.insert("label".to_owned(), Json::String(label));
    object.insert(
        "workspacePath".to_owned(),
        Json::String(workspace_path.to_owned()),
    );
    if let Some(identity) = identity {
        object.insert(
            "workspaceIdentity".to_owned(),
            Json::String(identity.to_owned()),
        );
    }
    if let Some(project_id) = context.get("projectId").and_then(Json::as_str) {
        object.insert("projectId".to_owned(), Json::String(project_id.to_owned()));
    }
    if let Some(host_id) = context.get("hostId").and_then(Json::as_str) {
        object.insert("hostId".to_owned(), Json::String(host_id.to_owned()));
    }
    Json::Object(object)
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    ZhCn,
    EnUs,
}

pub fn locale_from_str(value: Option<&str>) -> Locale {
    match value.map(str::trim).unwrap_or("") {
        "en-US" | "en" | "en_US" => Locale::EnUs,
        _ => Locale::ZhCn,
    }
}

pub fn msg(locale: Locale, key: &str) -> &'static str {
    match (locale, key) {
        (Locale::ZhCn, "botDisabled") => "当前 bot 未启用。",
        (Locale::EnUs, "botDisabled") => "This bot is not enabled.",
        (Locale::ZhCn, "groupOwnerOnly") => "仅绑定机器人的用户可以执行此操作。",
        (Locale::EnUs, "groupOwnerOnly") => "Only the bound bot owner can perform this action.",
        (Locale::ZhCn, "groupNotEnabled") => "此群尚未启用，请绑定用户 @机器人 /enable。",
        (Locale::EnUs, "groupNotEnabled") => {
            "This group is not enabled. Ask the bound owner to mention the bot with /enable."
        }
        (Locale::ZhCn, "groupDisabled") => "群聊已停用。已接收的任务保留在 Desktop。",
        (Locale::EnUs, "groupDisabled") => "Group disabled. Accepted work remains in Desktop.",
        (Locale::ZhCn, "privateChatOnly") => "Bots 暂不支持群聊，请在私聊中使用。",
        (Locale::EnUs, "privateChatOnly") => {
            "Bots do not support group chats yet. Please use a private chat."
        }
        (Locale::ZhCn, "bindPrivateOnly") => "Bots 只允许在私聊中绑定。",
        (Locale::EnUs, "bindPrivateOnly") => "Bots can only bind in a private chat.",
        (Locale::ZhCn, "userNotBound") => {
            "当前 bot 未绑定。请先在 WitCode UI 生成绑定码，然后发送 **/bind <code>**。"
        }
        (Locale::EnUs, "userNotBound") => {
            "This bot is not bound. Generate a bind code in the WitCode UI, then send **/bind <code>**."
        }
        (Locale::ZhCn, "commandNotAllowed") => "当前 bot 未启用这个命令。",
        (Locale::EnUs, "commandNotAllowed") => "This command is disabled for the current bot.",
        (Locale::ZhCn, "noWorkspaceAllowed") => {
            "没有可用 workspace，请先在 Bots 设置里允许 workspace。"
        }
        (Locale::EnUs, "noWorkspaceAllowed") => {
            "No workspace is available. Allow a workspace in Bots settings first."
        }
        (Locale::ZhCn, "bindCodeInvalid") => "绑定码无效或已过期，请在 WitCode UI 重新生成。",
        (Locale::EnUs, "bindCodeInvalid") => {
            "The bind code is invalid or expired. Generate a new one in the WitCode UI."
        }
        (Locale::ZhCn, "bindBotMissing") => "绑定失败：bot 不存在。",
        (Locale::EnUs, "bindBotMissing") => "Bind failed: bot does not exist.",
        (Locale::ZhCn, "bindSuccess") => "绑定成功。发送 **/帮助** 查看可用命令。",
        (Locale::EnUs, "bindSuccess") => {
            "Bound successfully. Send **/help** to see available commands."
        }
        (Locale::ZhCn, "weixinActivatedWelcome") => {
            "微信 Bot 已激活。发送 **/帮助** 查看命令，或直接描述你要做的事。"
        }
        (Locale::EnUs, "weixinActivatedWelcome") => {
            "Weixin bot is active. Send **/help** to see commands, or describe what you want to do."
        }
        (Locale::ZhCn, "helpTitle") => "WitCode 机器人命令：",
        (Locale::EnUs, "helpTitle") => "WitCode bot commands:",
        (Locale::ZhCn, "helpHelp") => "**/帮助** — 查看这份说明",
        (Locale::EnUs, "helpHelp") => "**/help** — Show this guide",
        (Locale::ZhCn, "helpBind") => "**/bind <code>** — 绑定当前聊天",
        (Locale::EnUs, "helpBind") => "**/bind <code>** — Bind this chat",
        (Locale::ZhCn, "helpStatus") => "**/状态** — 查看工作区、模型和任务状态",
        (Locale::EnUs, "helpStatus") => "**/status** — Show workspace, model, and task status",
        (Locale::ZhCn, "helpNew") => "/新建 或 /clear — 开始新的任务草稿",
        (Locale::EnUs, "helpNew") => "/new or /clear — Start a new task draft",
        (Locale::ZhCn, "helpWorkspace") => "**/项目** — 切换工作区",
        (Locale::EnUs, "helpWorkspace") => "**/project** — Switch workspace",
        (Locale::ZhCn, "helpModel") => "**/模型** — 切换模型",
        (Locale::EnUs, "helpModel") => "**/model** — Switch model",
        (Locale::ZhCn, "helpMode") => "**/模式** — 切换运行模式",
        (Locale::EnUs, "helpMode") => "**/mode** — Switch run mode",
        (Locale::ZhCn, "helpThoughtLevel") => "**/思考** — 切换思考级别",
        (Locale::EnUs, "helpThoughtLevel") => "**/think** — Switch thought level",
        (Locale::ZhCn, "helpReply") => "**/回复** — 切换回复详细程度",
        (Locale::EnUs, "helpReply") => "**/reply** — Switch reply detail",
        (Locale::ZhCn, "webhookSecretInvalid") => "Webhook secret 校验失败。",
        (Locale::EnUs, "webhookSecretInvalid") => "Webhook secret verification failed.",
        (Locale::ZhCn, "groupEnabled") => "群聊已启用。话题历史默认开启，同一工作区的文件共享，可能发生并发修改。",
        (Locale::EnUs, "groupEnabled") => "Group enabled. Topic history defaults on. Workspace files are shared and may be edited concurrently.",
        (Locale::ZhCn, "selectionCancelled") => "已取消。",
        (Locale::EnUs, "selectionCancelled") => "Cancelled.",
        (Locale::ZhCn, "stopSubmitted") => "已停止当前任务生成。",
        (Locale::EnUs, "stopSubmitted") => "Stopped the current task generation.",
        (Locale::ZhCn, "statusWorkspace") => "工作区",
        (Locale::EnUs, "statusWorkspace") => "Workspace",
        (Locale::ZhCn, "statusModel") => "模型",
        (Locale::EnUs, "statusModel") => "Model",
        (Locale::ZhCn, "statusTask") => "任务",
        (Locale::EnUs, "statusTask") => "Task",
        (Locale::ZhCn, "statusState") => "状态",
        (Locale::EnUs, "statusState") => "State",
        (Locale::ZhCn, "statusDraft") => "草稿",
        (Locale::EnUs, "statusDraft") => "Draft",
        (Locale::ZhCn, "draftState") => "draft",
        (Locale::EnUs, "draftState") => "draft",
        (Locale::ZhCn, "remoteDisconnectedStatus") => "当前远端项目未连接。请发送 **/重连** 恢复连接。",
        (Locale::EnUs, "remoteDisconnectedStatus") => "The remote project is disconnected. Send **/reconnect** to restore the connection.",
        (Locale::ZhCn, "remoteReconnectLocal") => "当前 workspace 是本地项目，不需要重连。发送 **/项目** 可切换远端项目。",
        (Locale::EnUs, "remoteReconnectLocal") => "The current workspace is a local project and does not need reconnecting. Send **/project** to switch remote projects.",
        (Locale::ZhCn, "newTaskDraft") => "已进入新任务草稿。",
        (Locale::EnUs, "newTaskDraft") => "Entered a new task draft.",
        (Locale::ZhCn, "taskServiceUnavailable") => "WitCode Agent 任务服务当前不可用，无法执行这条消息。",
        (Locale::EnUs, "taskServiceUnavailable") => "The WitCode Agent task service is currently unavailable, so this message could not be executed.",
        (Locale::ZhCn, "elicitationExpired") => "问答请求已过期，请在 WitCode UI 中处理。",
        (Locale::EnUs, "elicitationExpired") => "This question request has expired. Please handle it in the WitCode UI.",
        (Locale::ZhCn, "permissionExpired") => "权限请求已过期，请在 WitCode UI 中处理。",
        (Locale::EnUs, "permissionExpired") => "This permission request has expired. Please handle it in the WitCode UI.",
        (Locale::ZhCn, "modeLocked") => "机器人已锁定 **yolo** 运行模式，无法切换。",
        (Locale::EnUs, "modeLocked") => "This bot is locked to **yolo** run mode and cannot be switched.",
        (Locale::ZhCn, "modeMissing") => "未找到模式。",
        (Locale::EnUs, "modeMissing") => "Mode option not found.",
        (Locale::ZhCn, "replyMissing") => "未找到回复颗粒度。",
        (Locale::EnUs, "replyMissing") => "Reply granularity not found.",
        (Locale::ZhCn, "modelProviderMissing") => "未找到模型供应商。",
        (Locale::EnUs, "modelProviderMissing") => "Model provider not found.",
        (Locale::ZhCn, "modelMissing") => "未找到 model。",
        (Locale::EnUs, "modelMissing") => "Model not found.",
        (Locale::ZhCn, "workspaceMissing") => "未找到可用 workspace。",
        (Locale::EnUs, "workspaceMissing") => "No available workspace found.",
        (Locale::ZhCn, "taskMissing") => "未找到任务。",
        (Locale::EnUs, "taskMissing") => "Task not found.",
        (Locale::ZhCn, "noHistoryTasks") => "当前 workspace 没有历史任务。",
        (Locale::EnUs, "noHistoryTasks") => "There are no historical tasks in this workspace.",
        (Locale::ZhCn, "thoughtLevelMissing") => "当前模型不支持思考级别。",
        (Locale::EnUs, "thoughtLevelMissing") => "The current model does not support thought level.",
        (Locale::ZhCn, "topicPreparing") => "正在准备话题上下文，请稍候。",
        (Locale::EnUs, "topicPreparing") => "Topic context is being prepared. Please wait.",
        (Locale::ZhCn, "unknownCommand") => "未知命令：**/{command}**",
        (Locale::EnUs, "unknownCommand") => "Unknown command: **/{command}**",
        _ => "Unknown message.",
    }
}

pub fn msg_task_unavailable(locale: Locale) -> String {
    match locale {
        Locale::ZhCn => "WitCode Agent 任务服务当前不可用，无法执行这条消息。".to_owned(),
        Locale::EnUs => "The WitCode Agent task service is currently unavailable, so this message could not be executed.".to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotCommand {
    Message(String),
    TopicLeave,
    GroupHistory {
        enabled: Option<bool>,
    },
    QueueCancel {
        command_id: String,
    },
    GroupEnable,
    GroupDisable,
    Bind {
        code: String,
    },
    Help,
    SelectionCancel,
    Status,
    New,
    Reconnect,
    WorkspaceList,
    WorkspaceSet {
        value: String,
    },
    ModelList,
    ModelProviderSet {
        value: String,
    },
    ModelSet {
        value: String,
    },
    ModeList,
    ModeSet {
        value: String,
    },
    ThoughtLevelList,
    ThoughtLevelSet {
        value: String,
    },
    TaskList,
    TaskSet {
        value: String,
    },
    ReplyList,
    ReplySet {
        value: String,
    },
    Stop,
    PermissionRespond {
        value: String,
    },
    ElicitationSubmit,
    ElicitationRespond {
        value: String,
    },
    Approve {
        request_id: String,
        option_id: String,
    },
    Deny {
        request_id: String,
    },
    Unknown {
        name: String,
        raw: String,
    },
}

fn split_command(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let body = &trimmed[1..];
    match body.find(char::is_whitespace) {
        None => Some((body.to_lowercase(), String::new())),
        Some(index) => {
            let name = body[..index].to_lowercase();
            let rest = body[index..].trim().to_owned();
            Some((name, rest))
        }
    }
}

pub fn parse_bot_command(text: &str) -> BotCommand {
    let Some((name, rest)) = split_command(text) else {
        if text.trim() == "0" {
            return BotCommand::SelectionCancel;
        }
        return BotCommand::Message(text.to_owned());
    };
    match name.as_str() {
        "leave" => BotCommand::TopicLeave,
        "history" => {
            if rest.is_empty() || rest == "on" || rest == "off" {
                BotCommand::GroupHistory {
                    enabled: if rest.is_empty() {
                        None
                    } else {
                        Some(rest == "on")
                    },
                }
            } else {
                BotCommand::Unknown {
                    name,
                    raw: text.to_owned(),
                }
            }
        }
        "queue-cancel" if !rest.is_empty() => BotCommand::QueueCancel { command_id: rest },
        "queue-cancel" => BotCommand::Unknown {
            name,
            raw: text.to_owned(),
        },
        "enable" => BotCommand::GroupEnable,
        "disable" => BotCommand::GroupDisable,
        "bind" if !rest.is_empty() => BotCommand::Bind { code: rest },
        "bind" => BotCommand::Unknown {
            name,
            raw: text.to_owned(),
        },
        "help" | "帮助" => BotCommand::Help,
        "cancel" | "取消" => BotCommand::SelectionCancel,
        "status" | "状态" => BotCommand::Status,
        "new" | "clear" | "新建" => BotCommand::New,
        "reconnect" | "重连" => BotCommand::Reconnect,
        "workspace" | "project" | "项目" => {
            if rest.is_empty() {
                BotCommand::WorkspaceList
            } else {
                BotCommand::WorkspaceSet { value: rest }
            }
        }
        "model" | "模型" => {
            if rest.is_empty() {
                BotCommand::ModelList
            } else if let Some(value) = rest.strip_prefix("provider ") {
                BotCommand::ModelProviderSet {
                    value: value.trim().to_owned(),
                }
            } else if let Some(value) = rest.strip_prefix("model ") {
                BotCommand::ModelSet {
                    value: value.trim().to_owned(),
                }
            } else {
                BotCommand::ModelSet { value: rest }
            }
        }
        "mode" | "模式" => {
            if rest.is_empty() {
                BotCommand::ModeList
            } else {
                BotCommand::ModeSet { value: rest }
            }
        }
        "thoughtlevel" | "thought_level" | "thought-level" | "think" | "思考" => {
            if rest.is_empty() {
                BotCommand::ThoughtLevelList
            } else {
                BotCommand::ThoughtLevelSet { value: rest }
            }
        }
        "task" => {
            if rest.is_empty() {
                BotCommand::TaskList
            } else {
                BotCommand::TaskSet { value: rest }
            }
        }
        "reply" | "回复" => {
            if rest.is_empty() {
                BotCommand::ReplyList
            } else {
                BotCommand::ReplySet { value: rest }
            }
        }
        "stop" | "停止" => BotCommand::Stop,
        "permission" if !rest.is_empty() => BotCommand::PermissionRespond { value: rest },
        "permission" => BotCommand::Unknown {
            name,
            raw: text.to_owned(),
        },
        "elicitation" | "answer" | "回答" => {
            if rest.is_empty() {
                BotCommand::Unknown {
                    name,
                    raw: text.to_owned(),
                }
            } else if ["submit", "done", "完成", "提交"].contains(&rest.to_lowercase().as_str())
            {
                BotCommand::ElicitationSubmit
            } else {
                BotCommand::ElicitationRespond { value: rest }
            }
        }
        "approve" => {
            let mut parts = rest.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some(request_id), Some(option_id)) => BotCommand::Approve {
                    request_id: request_id.to_owned(),
                    option_id: option_id.to_owned(),
                },
                _ => BotCommand::Unknown {
                    name,
                    raw: text.to_owned(),
                },
            }
        }
        "deny" if !rest.is_empty() => BotCommand::Deny { request_id: rest },
        "deny" => BotCommand::Unknown {
            name,
            raw: text.to_owned(),
        },
        _ => BotCommand::Unknown {
            name,
            raw: text.to_owned(),
        },
    }
}

pub fn help_text(locale: Locale, bot: &Json, group_role: Option<&str>) -> String {
    let title = msg(locale, "helpTitle");
    let mut lines = vec![title.to_owned()];
    if let Some(role) = group_role {
        lines.push(match locale {
            Locale::ZhCn => "@当前机器人提交需求；/answer 回答自己发起请求中的问题。".to_owned(),
            Locale::EnUs => {
                "Mention this bot to submit a request. /answer answers your active question."
                    .to_owned()
            }
        });
        if role == "owner" {
            lines.push(
                "/enable · /disable · /task · /stop · /approve · /deny · /reconnect".to_owned(),
            );
            if bot
                .pointer("/allowedCommands/workspace")
                .and_then(Json::as_bool)
                != Some(false)
            {
                lines.push("/history on|off".to_owned());
            }
        }
    }
    let order = [
        ("help", "helpHelp"),
        ("bind", "helpBind"),
        ("status", "helpStatus"),
        ("new", "helpNew"),
        ("workspace", "helpWorkspace"),
        ("model", "helpModel"),
        ("mode", "helpMode"),
        ("thoughtLevel", "helpThoughtLevel"),
        ("reply", "helpReply"),
    ];
    for (command, key) in order {
        if group_role.is_some()
            && (command == "bind"
                || command == "reply"
                || (group_role == Some("member") && command != "help" && command != "status"))
        {
            continue;
        }
        if command == "help" || command == "bind" {
            lines.push(msg(locale, key).to_owned());
            continue;
        }
        if bot
            .pointer(&format!("/allowedCommands/{command}"))
            .and_then(Json::as_bool)
            == Some(false)
        {
            continue;
        }
        lines.push(msg(locale, key).to_owned());
    }
    lines.join("\n")
}

/// Builds a fresh authorization id.
pub fn new_authorization_id() -> String {
    Uuid::new_v4().to_string()
}
