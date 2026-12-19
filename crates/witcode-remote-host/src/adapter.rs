//! Production-shaped transport adapter built on `witcode-remote`.
//!
//! SSH / WSL / Docker targets go through the injected
//! [`witcode_remote::SourceServerTransport`] (for example
//! `CliSourceServerTransport` in production or
//! `MemorySourceServerTransport` in tests), reusing `witcode-remote`'s
//! compatibility manifest and release resolver contracts. Already-running
//! `server` targets go through an injectable [`ServerEndpointTransport`].
//! Source settings attachments are delegated to an optional
//! [`SettingsAttachmentTransport`]; absent a provider the adapter honestly
//! reports `None` so the manager returns an explicit error.

use std::cmp::Ordering;
use std::sync::Arc;

use witcode_remote::codes::{
    REMOTE_CONNECTION_CANCELED, REMOTE_CONNECTION_UNKNOWN, REMOTE_INSTALL_FAILED,
    SOURCE_SERVER_INSTALL_REQUIRED, SOURCE_SERVER_UPGRADE_REQUIRED,
};
use witcode_remote::compat::{
    compare_compatibility_versions, evaluate_source_server_compatibility,
};
use witcode_remote::model::{
    DockerTarget as RemoteDocker, ProfileTarget, SshTarget as RemoteSsh, WslTarget as RemoteWsl,
};
use witcode_remote::{
    BoxFuture, CompatibilityManifest, InstallOrUpdateOptions, ProbeResult, ReleaseResolveOptions,
    ReleaseResolver, ResolvedTarget, ServiceError, ServiceResult, SourceServerTransport,
    TransportContext,
};

use crate::transport::{
    sanitize_error_message, RemoteSessionTransport, RemoteTransportConnectRequest,
    RemoteTransportError, ServerEndpointConnectRequest, ServerEndpointTransport,
    SettingsAttachmentTransport, SourceSettingsAttachmentHandle, TransportBackend,
    TransportConnection,
};
use crate::types::{
    DockerTarget, RemoteTarget, ResolvedWslTarget, ServerCapabilities, SshTarget, TransientSecrets,
    WslTarget,
};

pub type WslTargetResolver =
    Arc<dyn Fn(Option<&str>, Option<&str>) -> ServiceResult<ResolvedWslTarget> + Send + Sync>;
pub type ProfileIdResolver = Arc<dyn Fn(&RemoteTarget) -> Option<String> + Send + Sync>;

#[derive(Clone)]
struct ConnectHints {
    profile_id: Option<String>,
    resolved_wsl_target: Option<ResolvedWslTarget>,
}

impl ConnectHints {
    fn error(&self, error: ServiceError) -> RemoteTransportError {
        RemoteTransportError::with_hints(
            error,
            self.profile_id.clone(),
            self.resolved_wsl_target.clone(),
        )
    }
}

fn install_required_error() -> ServiceError {
    ServiceError::new(
        "Source Server is not installed on the remote device; install it before connecting",
    )
    .with_code(SOURCE_SERVER_INSTALL_REQUIRED)
    .with_retryable(false)
}

fn upgrade_required_error(
    upgrade_target: &str,
    current_version: &str,
    minimum_version: &str,
) -> ServiceError {
    let message = format!(
        "Source Server version {current_version} is older than the minimum compatible version {minimum_version}; update the {upgrade_target}"
    );
    ServiceError::new(message)
        .with_code(SOURCE_SERVER_UPGRADE_REQUIRED)
        .with_retryable(false)
}

fn cancellation_error() -> ServiceError {
    ServiceError::new("Remote connection canceled")
        .with_code(REMOTE_CONNECTION_CANCELED)
        .with_retryable(true)
}

/// Best-effort close for an endpoint handle that will not be handed back to
/// the manager. Failures are logged (sanitized against the current request's
/// secret values plus conservative random-token redaction) and never replace
/// the original error the caller is about to return.
async fn close_server_endpoint_connection(
    endpoint: &dyn ServerEndpointTransport,
    handle: &str,
    context: &TransportContext,
    secrets: &[String],
) {
    if let Err(error) = endpoint.close(handle).await {
        let sanitized = sanitize_error_message(&error.message, secrets);
        let sanitized = sanitized.trim();
        let message = if sanitized.is_empty() {
            "Failed to close unused server endpoint connection".to_owned()
        } else {
            format!("Failed to close unused server endpoint connection: {sanitized}")
        };
        tracing::warn!("{message}");
        context.log("endpoint", message, Some("warn"), None);
    }
}

/// Transport adapter over `witcode-remote` plus injectable endpoint / attachment
/// providers.
pub struct SourceServerTransportAdapter {
    transport: Arc<dyn SourceServerTransport>,
    compatibility_manifest: CompatibilityManifest,
    release_resolver: Option<ReleaseResolver>,
    wsl_target_resolver: Option<WslTargetResolver>,
    profile_id_resolver: Option<ProfileIdResolver>,
    server_endpoint_transport: Option<Arc<dyn ServerEndpointTransport>>,
    settings_attachment_transport: Option<Arc<dyn SettingsAttachmentTransport>>,
}

impl SourceServerTransportAdapter {
    pub fn new(transport: Arc<dyn SourceServerTransport>) -> Self {
        let version = env!("CARGO_PKG_VERSION").to_owned();
        Self {
            transport,
            compatibility_manifest: CompatibilityManifest::new(version.clone(), version),
            release_resolver: None,
            wsl_target_resolver: None,
            profile_id_resolver: None,
            server_endpoint_transport: None,
            settings_attachment_transport: None,
        }
    }

    pub fn with_compatibility_manifest(mut self, manifest: CompatibilityManifest) -> Self {
        self.compatibility_manifest = manifest;
        self
    }

    pub fn with_release_resolver(mut self, resolver: ReleaseResolver) -> Self {
        self.release_resolver = Some(resolver);
        self
    }

    pub fn with_wsl_target_resolver(mut self, resolver: WslTargetResolver) -> Self {
        self.wsl_target_resolver = Some(resolver);
        self
    }

    pub fn with_profile_id_resolver(mut self, resolver: ProfileIdResolver) -> Self {
        self.profile_id_resolver = Some(resolver);
        self
    }

    pub fn with_server_endpoint_transport(
        mut self,
        transport: Arc<dyn ServerEndpointTransport>,
    ) -> Self {
        self.server_endpoint_transport = Some(transport);
        self
    }

    pub fn with_settings_attachment_transport(
        mut self,
        transport: Arc<dyn SettingsAttachmentTransport>,
    ) -> Self {
        self.settings_attachment_transport = Some(transport);
        self
    }

    fn resolve_profile_id(&self, target: &RemoteTarget) -> Option<String> {
        self.profile_id_resolver
            .as_ref()
            .and_then(|resolver| resolver(target))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    fn resolve_wsl(
        &self,
        wsl: &WslTarget,
    ) -> ServiceResult<(WslTarget, Option<ResolvedWslTarget>)> {
        if let Some(resolver) = &self.wsl_target_resolver {
            let resolved = resolver(wsl.distro.as_deref(), wsl.user.as_deref())?;
            if resolved.distro.trim().is_empty() || resolved.user.trim().is_empty() {
                return Err(ServiceError::new(
                    "WSL target resolution returned an empty identity",
                ));
            }
            let target = WslTarget {
                distro: Some(resolved.distro.clone()),
                user: Some(resolved.user.clone()),
            };
            Ok((target, Some(resolved)))
        } else if let (Some(distro), Some(user)) = (
            wsl.distro
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty()),
            wsl.user
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty()),
        ) {
            let resolved = ResolvedWslTarget {
                distro: distro.to_owned(),
                user: user.to_owned(),
            };
            Ok((
                WslTarget {
                    distro: Some(distro.to_owned()),
                    user: Some(user.to_owned()),
                },
                Some(resolved),
            ))
        } else {
            Ok((wsl.clone(), None))
        }
    }

    async fn install_or_update(
        &self,
        target: &ResolvedTarget,
        probe: &ProbeResult,
        force: bool,
        context: &TransportContext,
    ) -> ServiceResult<()> {
        let Some(resolver) = &self.release_resolver else {
            return Err(ServiceError::new(
                "Source Server update release is unavailable",
            ));
        };
        let release = resolver(
            probe.clone(),
            target.target.clone(),
            ReleaseResolveOptions {
                signal: context.signal.clone(),
                on_log: context.on_log.clone(),
                metadata_only: false,
            },
        )
        .await?
        .ok_or_else(|| ServiceError::new("Source Server update release is unavailable"))?;
        self.transport
            .install_or_update(
                target,
                &release,
                InstallOrUpdateOptions {
                    force,
                    allow_downgrade: false,
                },
                context.clone(),
            )
            .await
    }

    async fn connect_source_server(
        &self,
        target: ResolvedTarget,
        hints: ConnectHints,
        confirm_install: bool,
        context: &TransportContext,
    ) -> Result<TransportConnection, RemoteTransportError> {
        let mut install_attempted = false;
        let mut upgrade_attempted = false;
        let mut probe = self
            .transport
            .probe(&target, context.clone())
            .await
            .map_err(|error| hints.error(error))?;
        context
            .throw_if_aborted()
            .map_err(|error| hints.error(error))?;

        loop {
            context
                .throw_if_aborted()
                .map_err(|error| hints.error(error))?;
            if !probe.installed {
                if !confirm_install || install_attempted {
                    return Err(hints.error(install_required_error()));
                }
                install_attempted = true;
                self.install_or_update(&target, &probe, false, context)
                    .await
                    .map_err(|error| hints.error(error))?;
                context
                    .throw_if_aborted()
                    .map_err(|error| hints.error(error))?;
                probe = self
                    .transport
                    .probe(&target, context.clone())
                    .await
                    .map_err(|error| hints.error(error))?;
                if !probe.installed {
                    return Err(hints.error(
                        ServiceError::new("Source Server installation did not complete")
                            .with_code(REMOTE_INSTALL_FAILED)
                            .with_retryable(true),
                    ));
                }
                continue;
            }

            let installed_version = probe
                .installed_version
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown");
            let installed_compatible = compare_compatibility_versions(
                installed_version,
                &self.compatibility_manifest.min_compatible_version,
            )
            .map(|ordering| ordering != Ordering::Less)
            .unwrap_or(false);
            if !installed_compatible {
                if !confirm_install || upgrade_attempted {
                    return Err(hints.error(upgrade_required_error(
                        "server",
                        installed_version,
                        &self.compatibility_manifest.min_compatible_version,
                    )));
                }
                upgrade_attempted = true;
                self.install_or_update(&target, &probe, true, context)
                    .await
                    .map_err(|error| hints.error(error))?;
                context
                    .throw_if_aborted()
                    .map_err(|error| hints.error(error))?;
                probe = self
                    .transport
                    .probe(&target, context.clone())
                    .await
                    .map_err(|error| hints.error(error))?;
                continue;
            }

            let mut ingress = self
                .transport
                .ensure_daemon(&target, probe.daemon_status.clone(), context.clone())
                .await
                .map_err(|error| hints.error(error))?;
            context
                .throw_if_aborted()
                .map_err(|error| hints.error(error))?;
            let handshake = match self
                .transport
                .handshake(&target, &ingress, context.clone())
                .await
            {
                Ok(info) => info,
                Err(error) => {
                    if !ingress.reused_probe_status {
                        return Err(hints.error(error));
                    }
                    tracing::warn!(
                        "Reused Source Server did not respond; checking it with serve --daemon"
                    );
                    context.log(
                        "daemon",
                        "Reused Source Server did not respond; checking it with serve --daemon",
                        None,
                        None,
                    );
                    ingress = self
                        .transport
                        .ensure_daemon(&target, None, context.clone())
                        .await
                        .map_err(|error| hints.error(error))?;
                    context
                        .throw_if_aborted()
                        .map_err(|error| hints.error(error))?;
                    self.transport
                        .handshake(&target, &ingress, context.clone())
                        .await
                        .map_err(|error| hints.error(error))?
                }
            };

            let Some(server_compatibility) = handshake.compatibility.clone() else {
                return Err(hints.error(upgrade_required_error(
                    "server",
                    &handshake.version,
                    &self.compatibility_manifest.min_compatible_version,
                )));
            };
            let evaluation = evaluate_source_server_compatibility(
                &self.compatibility_manifest,
                &server_compatibility,
            );
            if !evaluation.compatible {
                if let Some(upgrade_target) = evaluation.upgrade_target.as_deref() {
                    if upgrade_target == "server" && confirm_install && !upgrade_attempted {
                        upgrade_attempted = true;
                        self.install_or_update(&target, &probe, true, context)
                            .await
                            .map_err(|error| hints.error(error))?;
                        context
                            .throw_if_aborted()
                            .map_err(|error| hints.error(error))?;
                        probe = self
                            .transport
                            .probe(&target, context.clone())
                            .await
                            .map_err(|error| hints.error(error))?;
                        continue;
                    }
                    return Err(hints.error(upgrade_required_error(
                        upgrade_target,
                        &evaluation.older_version,
                        &evaluation.required_minimum_version,
                    )));
                }
                return Err(hints.error(upgrade_required_error(
                    "server",
                    &evaluation.older_version,
                    &evaluation.required_minimum_version,
                )));
            }

            let source_server_id = handshake.server_id.clone();
            let transport_handle = format!("source-server:{}:{}", target.kind(), source_server_id);
            return Ok(TransportConnection {
                transport_handle,
                backend: TransportBackend::SourceServer,
                source_server_id: Some(source_server_id),
                profile_id: hints.profile_id.clone(),
                resolved_wsl_target: hints.resolved_wsl_target.clone(),
                server_version: Some(handshake.version),
                capabilities: ServerCapabilities::from_json(&handshake.capabilities),
            });
        }
    }

    async fn connect_server_target(
        &self,
        target: &crate::types::ServerTarget,
        secrets: &TransientSecrets,
        hints: ConnectHints,
        context: &TransportContext,
    ) -> Result<TransportConnection, RemoteTransportError> {
        context
            .throw_if_aborted()
            .map_err(|error| hints.error(error))?;
        let Some(endpoint) = &self.server_endpoint_transport else {
            return Err(hints.error(
                ServiceError::new("Server target transport is unavailable")
                    .with_code(REMOTE_CONNECTION_UNKNOWN)
                    .with_retryable(false),
            ));
        };
        let request = ServerEndpointConnectRequest {
            url: target.url.clone(),
            token: secrets.token.clone(),
            name: target.name.clone(),
            server_id: target.server_id.clone(),
            workspace_path: target.workspace_path.clone(),
        };
        let connection = endpoint
            .connect(&request, context.clone())
            .await
            .map_err(|error| hints.error(error))?;
        let secret_values = secrets.secret_values(&RemoteTarget::Server(target.clone()));
        if context.throw_if_aborted().is_err() {
            close_server_endpoint_connection(
                endpoint.as_ref(),
                &connection.handle,
                context,
                &secret_values,
            )
            .await;
            return Err(hints.error(cancellation_error()));
        }
        let server_id = connection.server_id.trim().to_owned();
        if server_id.is_empty() {
            close_server_endpoint_connection(
                endpoint.as_ref(),
                &connection.handle,
                context,
                &secret_values,
            )
            .await;
            return Err(hints.error(
                ServiceError::new("Server endpoint did not report a serverId")
                    .with_code(REMOTE_CONNECTION_UNKNOWN)
                    .with_retryable(false),
            ));
        }
        Ok(TransportConnection {
            transport_handle: connection.handle,
            backend: TransportBackend::ServerEndpoint,
            source_server_id: Some(server_id),
            profile_id: hints.profile_id.clone(),
            resolved_wsl_target: None,
            server_version: connection.version,
            capabilities: connection.capabilities,
        })
    }
}

fn resolved_target_from_ssh(ssh: &SshTarget, secrets: &TransientSecrets) -> ResolvedTarget {
    ResolvedTarget {
        target: ProfileTarget::Ssh(RemoteSsh {
            host: ssh.host.clone(),
            port: ssh.port,
            username: ssh.username.clone(),
            ssh_config_alias: ssh.ssh_config_alias.clone(),
            private_key_path: ssh.private_key_path.clone(),
            asset_install_mode: ssh.asset_install_mode.clone(),
            resource_packages: ssh.resource_packages.clone(),
            password_credential_key: None,
            private_key_passphrase_credential_key: None,
        }),
        password: secrets.password.clone(),
        private_key_passphrase: secrets.private_key_passphrase.clone(),
    }
}

fn resolved_target_from_wsl(wsl: &WslTarget) -> ResolvedTarget {
    ResolvedTarget {
        target: ProfileTarget::Wsl(RemoteWsl {
            distro: wsl.distro.clone(),
            user: wsl.user.clone(),
        }),
        password: None,
        private_key_passphrase: None,
    }
}

fn resolved_target_from_docker(docker: &DockerTarget) -> ResolvedTarget {
    ResolvedTarget {
        target: ProfileTarget::Docker(RemoteDocker {
            container: docker.container.clone(),
        }),
        password: None,
        private_key_passphrase: None,
    }
}

impl RemoteSessionTransport for SourceServerTransportAdapter {
    fn connect<'a>(
        &'a self,
        request: &'a RemoteTransportConnectRequest,
        context: TransportContext,
    ) -> BoxFuture<'a, Result<TransportConnection, RemoteTransportError>> {
        Box::pin(async move {
            let confirm_install = request.context.confirm_source_server_install;
            match &request.target {
                RemoteTarget::Ssh(ssh) => {
                    let hints = ConnectHints {
                        profile_id: self.resolve_profile_id(&request.target),
                        resolved_wsl_target: None,
                    };
                    let resolved = resolved_target_from_ssh(ssh, &request.secrets);
                    self.connect_source_server(resolved, hints, confirm_install, &context)
                        .await
                }
                RemoteTarget::Wsl(wsl) => {
                    let base_profile_id = self.resolve_profile_id(&request.target);
                    let (effective, resolved_wsl) = self.resolve_wsl(wsl).map_err(|error| {
                        ConnectHints {
                            profile_id: base_profile_id.clone(),
                            resolved_wsl_target: None,
                        }
                        .error(error)
                    })?;
                    let hints = ConnectHints {
                        profile_id: base_profile_id,
                        resolved_wsl_target: resolved_wsl,
                    };
                    let resolved = resolved_target_from_wsl(&effective);
                    self.connect_source_server(resolved, hints, confirm_install, &context)
                        .await
                }
                RemoteTarget::Docker(docker) => {
                    let hints = ConnectHints {
                        profile_id: self.resolve_profile_id(&request.target),
                        resolved_wsl_target: None,
                    };
                    let resolved = resolved_target_from_docker(docker);
                    self.connect_source_server(resolved, hints, confirm_install, &context)
                        .await
                }
                RemoteTarget::Server(server) => {
                    let hints = ConnectHints {
                        profile_id: self.resolve_profile_id(&request.target),
                        resolved_wsl_target: None,
                    };
                    self.connect_server_target(server, &request.secrets, hints, &context)
                        .await
                }
            }
        })
    }

    fn close<'a>(
        &'a self,
        connection: &'a TransportConnection,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            match connection.backend {
                TransportBackend::SourceServer => Ok(()),
                TransportBackend::ServerEndpoint => {
                    let Some(endpoint) = &self.server_endpoint_transport else {
                        return Err(ServiceError::new("Server target transport is unavailable")
                            .with_code(REMOTE_CONNECTION_UNKNOWN)
                            .with_retryable(false));
                    };
                    endpoint.close(&connection.transport_handle).await
                }
            }
        })
    }

    fn request_settings_attachment<'a>(
        &'a self,
        connection: &'a TransportConnection,
    ) -> BoxFuture<'a, ServiceResult<Option<SourceSettingsAttachmentHandle>>> {
        Box::pin(async move {
            let Some(provider) = &self.settings_attachment_transport else {
                return Ok(None);
            };
            let Some(source_server_id) = connection
                .source_server_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return Ok(None);
            };
            provider.open(source_server_id, connection).await
        })
    }

    fn release_settings_attachment<'a>(
        &'a self,
        handle: &'a SourceSettingsAttachmentHandle,
    ) -> BoxFuture<'a, ServiceResult<()>> {
        Box::pin(async move {
            let Some(provider) = &self.settings_attachment_transport else {
                return Ok(());
            };
            provider.release(handle).await
        })
    }
}
