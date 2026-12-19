//! Native Rust implementation of the WitCode v4.2.0 `conversation-share`
//! ServiceChannel (11 methods + `onDynamicPublishProgress` /
//! `onDynamicImportProgress` events).
//!
//! - Real HTTP client (`reqwest` + rustls) with injectable API base URL,
//!   credential provider/static token and extra headers; no fake success.
//! - Preflight/publish implement row selection, structure sanitization,
//!   public allow-list projection, artifact discovery/inline images, artifact
//!   manifest validation, prepare/upload/confirm (including `3215` polling).
//! - Import implements continuation integrity verification, local artifact
//!   installation with type/signature checks, offline read-only copies,
//!   shared-context markdown formatting, imported session creation through
//!   `witcode-session`, marker recovery and a persistent completed-import index.
//! - All local state is derived from [`WitcodePaths`] and can be redirected for
//!   tests through [`ConversationShareServiceOptions`].

// ShareError intentionally mirrors the rich upstream RPC error value (name,
// kind, request ids, rejection payload, diagnostics, issues); boxing it would
// break the public struct shape expected by callers.
#![allow(clippy::result_large_err)]

pub mod artifacts;
pub mod channel;
pub mod error;
pub mod events;
pub mod http_client;
pub mod integrity;
pub mod issue;
pub mod preview_refs;
pub mod projection;
pub mod rows;
pub mod service;
pub mod sources;
pub mod store;
pub mod types;
pub mod util;
pub mod wire;

pub use channel::{
    implemented_channel_names, register_all, register_conversation_share_channel,
    ConversationShareChannel, CONVERSATION_SHARE_EVENTS, CONVERSATION_SHARE_METHODS,
};
pub use error::{ShareError, ShareResult, CLIENT_ERROR_NAME, SERVICE_ERROR_NAME};
pub use http_client::{ShareTokenProvider, TokenFuture};
pub use service::{ConversationShareService, ConversationShareServiceOptions, ShareNowFn};
pub use sources::{
    ArtifactStat, AttachmentRead, AttachmentTarget, ConversationShareSource,
    CreateImportedSessionParams, LocalConversationShareSource, MaterializedArtifact,
    SessionSummary, ShareBoxFuture,
};
pub use types::{
    ConversationShareCapabilities, ConversationShareContinuation, ConversationShareImportProgress,
    ConversationShareManagedItem, ConversationShareManagedList, ConversationSharePreflightInput,
    ConversationSharePreflightResult, ConversationSharePreview, ConversationSharePublishProgress,
    ConversationShareRecord, GetContinuationInput, GetImportedConversationInput,
    ImportConversationShareInput, ImportConversationShareResult, ImportedConversationShare,
    PublishTextConversationInput, IMPORT_PROGRESS_EVENT, PUBLISH_PROGRESS_EVENT,
};
