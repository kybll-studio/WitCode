//! Native `bots` service: configuration, provider adapters, callbacks,
//! inbound command routing, channel replies and topic resources.

pub mod channel;
pub mod providers;
pub mod service;
pub mod storage;
pub mod types;

pub use channel::{register_bots_channel, BotsChannel, BOTS_CHANNEL_NAME, BOTS_METHODS};
pub use providers::{
    feishu as feishu_provider, telegram as telegram_provider, webhook as webhook_provider,
    weixin as weixin_provider, BotEndpoints,
};
pub use service::{
    BotAutomationWatcher, BotPromptHandler, BotTaskServiceProvider, BotTopicSummaryProvider,
    BotWorkspaceRefsProvider, BotsService, BotsServiceOptions,
};
pub use storage::{BotsRepository, BotsStorageIssue};
