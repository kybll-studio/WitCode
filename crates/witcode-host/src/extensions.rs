//! Late-bound service-channel extensions.
//!
//! `witcode-agent-service` and `witcode-task-service` build on `witcode-host`, so
//! `witcode-host` cannot depend on them directly without a Cargo dependency
//! cycle. Instead the host exposes this object-safe extension point:
//!
//! - [`HostChannelExtension`] supplies context-free channel handlers
//!   ([`HostChannel`] = `Arc<dyn ServerChannel<()>>`);
//! - [`ContextFreeChannel`] adapts them to any RPC connection context `C`;
//! - [`HostRuntime`] owns the shared [`HostServices`] plus strong references
//!   to the installed extensions, keeping their channels registered for the
//!   lifetime of the host without creating an `Arc` cycle (the native
//!   `witcode-agent` service itself holds an `Arc<HostServices>`).
//!
//! Every channel registered by the host ignores the per-connection context
//! (`witcode-agent` and `witcode-task` handlers use `_ctx`), so context-free
//! delegation is exact. An extension that needs `C` is outside this contract.

use std::marker::PhantomData;
use std::sync::Arc;

use witcode_rpc::{
    BoxFuture, CancellationToken, ChannelServer, Error, EventListener, ServerChannel, Subscription,
    Value,
};

use crate::channels::{is_known_channel_name, EXTENSION_CHANNELS};
use crate::error::{HostError, HostResult};
use crate::services::HostServices;

#[path = "extensions_impl/mod.rs"]
pub mod backend;

/// Context-free channel handler contributed by a [`HostChannelExtension`].
///
/// The concrete `witcode-agent` / `witcode-task` channel adapters implement
/// `ServerChannel<C>` for every context `C`; registering them as
/// `ServerChannel<()>` lets the host erase `C` behind one object-safe trait.
pub type HostChannel = Arc<dyn ServerChannel<()>>;

/// One `(channel name, handler)` pair registered by an extension.
pub type HostChannelEntry = (&'static str, HostChannel);

/// Late-bound extension contributing extra service channels to the host.
pub trait HostChannelExtension: Send + Sync {
    /// Contract channel names registered by this extension.
    fn channel_names(&self) -> &'static [&'static str];

    /// Channel handlers to register on each new RPC connection. The supplied
    /// names must match [`HostChannelExtension::channel_names`] one-to-one.
    fn channels(&self) -> Vec<HostChannelEntry>;
}

/// Adapts a context-free [`HostChannel`] to [`ServerChannel<C>`] for any RPC
/// connection context `C`.
///
/// The delegated handler receives a dummy `()` context: the connection's real
/// `ctx` is never forwarded because the wrapped handlers are context-free.
pub struct ContextFreeChannel<C: Send + Sync + 'static> {
    inner: HostChannel,
    _marker: PhantomData<fn() -> C>,
}

impl<C: Send + Sync + 'static> ContextFreeChannel<C> {
    pub fn new(inner: HostChannel) -> Self {
        Self {
            inner,
            _marker: PhantomData,
        }
    }
}

impl<C: Send + Sync + 'static> ServerChannel<C> for ContextFreeChannel<C> {
    fn call<'a>(
        &'a self,
        _ctx: Arc<C>,
        command: &'a str,
        arg: Value,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, Error>> {
        self.inner
            .call(Arc::new(()), command, arg, cancellation_token)
    }

    fn listen(
        &self,
        _ctx: Arc<C>,
        event: &str,
        arg: Value,
        listener: EventListener,
    ) -> Result<Subscription, Error> {
        self.inner.listen(Arc::new(()), event, arg, listener)
    }
}

/// Owns the shared [`HostServices`] together with the extensions installed
/// into it.
///
/// `HostServices` keeps only `Weak` handles to extensions; holding the
/// [`HostRuntime`] keeps them alive (and therefore keeps their channels
/// registered). This avoids an `Arc` reference cycle because the native
/// `witcode-agent` service holds an `Arc<HostServices>` of its own.
pub struct HostRuntime {
    services: Arc<HostServices>,
    extensions: Vec<Arc<dyn HostChannelExtension>>,
}

impl HostRuntime {
    /// Wraps shared host services in a runtime that can own extensions.
    pub fn new(services: Arc<HostServices>) -> Self {
        Self {
            services,
            extensions: Vec::new(),
        }
    }

    /// Shared host services.
    pub fn services(&self) -> &Arc<HostServices> {
        &self.services
    }

    /// Installs an extension so [`crate::register_all`] registers its channels
    /// on every new connection.
    ///
    /// Validates that every supplied channel is a contract extension channel,
    /// is not already owned by the built-in inventory or another installed
    /// extension, and is supplied exactly once.
    pub fn install_extension(
        &mut self,
        extension: Arc<dyn HostChannelExtension>,
    ) -> HostResult<()> {
        let names = extension.channel_names();
        if names.is_empty() {
            return Err(HostError::Extension(
                "channel extension registered no channels".to_owned(),
            ));
        }
        let channels = extension.channels();
        for name in names {
            if !is_known_channel_name(name) {
                return Err(HostError::Extension(format!(
                    "unknown channel `{name}`: not in the host channel contract"
                )));
            }
            if !EXTENSION_CHANNELS.contains(name) {
                return Err(HostError::Extension(format!(
                    "channel `{name}` is owned by the built-in host inventory"
                )));
            }
            if self
                .extensions
                .iter()
                .any(|existing| existing.channel_names().contains(name))
            {
                return Err(HostError::Extension(format!(
                    "channel `{name}` is already provided by an installed extension"
                )));
            }
            let occurrences = channels
                .iter()
                .filter(|(channel, _)| channel == name)
                .count();
            if occurrences != 1 {
                return Err(HostError::Extension(format!(
                    "channel `{name}` must be supplied exactly once (got {occurrences})"
                )));
            }
        }
        for (name, _) in &channels {
            if !names.contains(name) {
                return Err(HostError::Extension(format!(
                    "extension supplied undeclared channel `{name}`"
                )));
            }
        }
        self.services
            .register_extension_weak(Arc::downgrade(&extension));
        self.extensions.push(extension);
        Ok(())
    }

    /// Channel names provided by installed extensions, in installation order.
    pub fn extension_channel_names(&self) -> Vec<&'static str> {
        self.extensions
            .iter()
            .flat_map(|extension| extension.channel_names().iter().copied())
            .collect()
    }

    /// Extension channel names required by the 66-channel contract that are
    /// not installed in this runtime.
    pub fn missing_channel_names(&self) -> Vec<&'static str> {
        let installed = self.extension_channel_names();
        EXTENSION_CHANNELS
            .iter()
            .copied()
            .filter(|name| !installed.contains(name))
            .collect()
    }

    /// Registers built-in channels plus every installed extension on `server`.
    pub fn register_all<C: Send + Sync + 'static>(&self, server: &ChannelServer<C>) {
        crate::channels::register_all(server, &self.services);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EchoChannel {
        calls: Arc<AtomicUsize>,
    }

    impl<C: Send + Sync + 'static> ServerChannel<C> for EchoChannel {
        fn call<'a>(
            &'a self,
            _ctx: Arc<C>,
            command: &'a str,
            arg: Value,
            _cancellation_token: CancellationToken,
        ) -> BoxFuture<'a, Result<Value, Error>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let payload = match &arg {
                    Value::String(text) => text.clone(),
                    other => format!("{other:?}"),
                };
                Ok(Value::from(format!("{command}:{payload}")))
            })
        }

        fn listen(
            &self,
            _ctx: Arc<C>,
            event: &str,
            _arg: Value,
            _listener: EventListener,
        ) -> Result<Subscription, Error> {
            Err(Error::new(format!("event {event} unsupported")))
        }
    }

    struct TestExtension {
        names: &'static [&'static str],
        calls: Arc<AtomicUsize>,
    }

    impl HostChannelExtension for TestExtension {
        fn channel_names(&self) -> &'static [&'static str] {
            self.names
        }

        fn channels(&self) -> Vec<HostChannelEntry> {
            self.names
                .iter()
                .map(|name| {
                    let channel: HostChannel = Arc::new(EchoChannel {
                        calls: Arc::clone(&self.calls),
                    });
                    (*name, channel)
                })
                .collect()
        }
    }

    fn dummy_services(dir: &std::path::Path) -> Arc<HostServices> {
        Arc::new(
            HostServices::new(witcode_storage::paths::WitcodePaths::with_base_dir(dir))
                .expect("host services"),
        )
    }

    #[test]
    fn extension_installation_validates_channel_ownership_and_uniqueness() {
        let dir = tempfile::tempdir().expect("tempdir");
        let services = dummy_services(dir.path());
        let mut runtime = HostRuntime::new(services);
        let calls = Arc::new(AtomicUsize::new(0));

        // Unknown contract name rejected.
        let unknown = Arc::new(TestExtension {
            names: &["not-a-channel"],
            calls: Arc::clone(&calls),
        });
        let error = runtime
            .install_extension(unknown)
            .expect_err("unknown channel must be rejected");
        assert!(error
            .to_string()
            .contains("not in the host channel contract"));

        // Built-in channel name rejected.
        let builtin = Arc::new(TestExtension {
            names: &["setting"],
            calls: Arc::clone(&calls),
        });
        let error = runtime
            .install_extension(builtin)
            .expect_err("built-in channel must be rejected");
        assert!(error.to_string().contains("built-in host inventory"));

        // Valid extension channel accepted once; duplicate rejected.
        let task = Arc::new(TestExtension {
            names: &["witcode-task"],
            calls: Arc::clone(&calls),
        });
        runtime
            .install_extension(Arc::clone(&task) as Arc<dyn HostChannelExtension>)
            .expect("first install");
        let duplicate = Arc::new(TestExtension {
            names: &["witcode-task"],
            calls,
        });
        let error = runtime
            .install_extension(duplicate)
            .expect_err("duplicate channel must be rejected");
        assert!(error.to_string().contains("already provided"));
        assert_eq!(
            runtime.extension_channel_names(),
            vec![EXTENSION_CHANNELS[0]]
        );
        assert_eq!(runtime.missing_channel_names(), vec![EXTENSION_CHANNELS[1]]);
        assert_eq!(
            runtime.services().uncovered_channel_names(),
            vec![EXTENSION_CHANNELS[1]]
        );
    }

    #[tokio::test]
    async fn context_free_channel_delegates_without_forwarding_context() {
        let calls = Arc::new(AtomicUsize::new(0));
        let inner: HostChannel = Arc::new(EchoChannel {
            calls: Arc::clone(&calls),
        });
        let channel = ContextFreeChannel::<String>::new(inner);
        let result = <ContextFreeChannel<String> as ServerChannel<String>>::call(
            &channel,
            Arc::new("real-context".to_owned()),
            "ping",
            Value::from("payload"),
            CancellationToken::never(),
        )
        .await
        .expect("context-free call");
        assert_eq!(result, Value::from("ping:payload"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
