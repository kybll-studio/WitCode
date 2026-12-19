//! `witcode-rpc` channel handlers for the six prompt-asset services.
//!
//! Each service exposes its upstream method set through `ServerChannel::call`
//! (positional argument array, JSON-ish wire values) and, since the six v4.2
//! channels have no contract events, returns `Event not found: <event>` from
//! `listen`.

use std::sync::Arc;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};
use witcode_shared::channels::service_channels;

use crate::commands::CommandsService;
use crate::hooks::HooksService;
use crate::memory::MemoryService;
use crate::output_style::OutputStyleService;
use crate::skills::SkillsService;
use crate::subagents::SubagentsService;
use crate::util::event_not_found;

macro_rules! define_asset_channel {
    ($channel:ident, $service:ty, $register:ident, $name:path) => {
        pub struct $channel {
            service: Arc<$service>,
        }

        impl $channel {
            pub fn new(service: impl Into<Arc<$service>>) -> Self {
                Self {
                    service: service.into(),
                }
            }

            pub fn channel_name() -> &'static str {
                $name
            }
        }

        impl<C: Send + Sync + 'static> ServerChannel<C> for $channel {
            fn call<'a>(
                &'a self,
                _ctx: Arc<C>,
                command: &'a str,
                arg: Value,
                _cancellation_token: CancellationToken,
            ) -> BoxFuture<'a, Result<Value, Error>> {
                Box::pin(async move { self.service.dispatch(command, &arg).await })
            }

            fn listen(
                &self,
                _ctx: Arc<C>,
                event: &str,
                _arg: Value,
                _listener: EventListener,
            ) -> Result<Subscription, Error> {
                Err(event_not_found(event))
            }
        }

        impl<C: Send + Sync + 'static> ServerChannel<C> for $service {
            fn call<'a>(
                &'a self,
                _ctx: Arc<C>,
                command: &'a str,
                arg: Value,
                _cancellation_token: CancellationToken,
            ) -> BoxFuture<'a, Result<Value, Error>> {
                Box::pin(async move { self.dispatch(command, &arg).await })
            }

            fn listen(
                &self,
                _ctx: Arc<C>,
                event: &str,
                _arg: Value,
                _listener: EventListener,
            ) -> Result<Subscription, Error> {
                Err(event_not_found(event))
            }
        }

        /// Registers the channel on a [`witcode_rpc::ChannelServer`].
        pub fn $register<C: Send + Sync + 'static>(
            server: &ChannelServer<C>,
            service: impl Into<Arc<$service>>,
        ) {
            server.register_channel($name, Arc::new($channel::new(service)));
        }
    };
}

define_asset_channel!(
    CommandsChannel,
    CommandsService,
    register_commands_channel,
    service_channels::COMMANDS
);
define_asset_channel!(
    SkillsChannel,
    SkillsService,
    register_skills_channel,
    service_channels::SKILLS
);
define_asset_channel!(
    SubagentsChannel,
    SubagentsService,
    register_subagents_channel,
    service_channels::SUBAGENTS
);
define_asset_channel!(
    HooksChannel,
    HooksService,
    register_hooks_channel,
    service_channels::HOOKS
);
define_asset_channel!(
    MemoryChannel,
    MemoryService,
    register_memory_channel,
    service_channels::MEMORY
);
define_asset_channel!(
    OutputStyleChannel,
    OutputStyleService,
    register_output_style_channel,
    service_channels::OUTPUT_STYLE
);

/// Registers all six prompt-asset channels (`commands`, `skills`,
/// `subagents`, `hooks`, `memory`, `output-style`) on `server`.
pub fn register_all<C: Send + Sync + 'static>(
    server: &ChannelServer<C>,
    commands: impl Into<Arc<CommandsService>>,
    skills: impl Into<Arc<SkillsService>>,
    subagents: impl Into<Arc<SubagentsService>>,
    hooks: impl Into<Arc<HooksService>>,
    memory: impl Into<Arc<MemoryService>>,
    output_style: impl Into<Arc<OutputStyleService>>,
) {
    register_commands_channel(server, commands);
    register_skills_channel(server, skills);
    register_subagents_channel(server, subagents);
    register_hooks_channel(server, hooks);
    register_memory_channel(server, memory);
    register_output_style_channel(server, output_style);
}

/// Channel names implemented by this crate.
pub fn implemented_channel_names() -> [&'static str; 6] {
    [
        service_channels::COMMANDS,
        service_channels::SKILLS,
        service_channels::SUBAGENTS,
        service_channels::HOOKS,
        service_channels::MEMORY,
        service_channels::OUTPUT_STYLE,
    ]
}
