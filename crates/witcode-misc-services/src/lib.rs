//! WitCode v4.2.0 native Rust miscellaneous ServiceChannel services.
//!
//! Implements eight WitCode ServiceChannel handlers required by the desktop host:
//!
//! | Channel | Service | Contract methods / events |
//! |---|---|---|
//! | `cloud-content` | [`CloudContentService`] | `prepare`, `readPublishedMedia`, `release` |
//! | `highspeed-card` | [`HighspeedCardService`] | `prepareTurn`, `getSnapshot`, `invalidateCard`, `getCurrentOwnerKey`, `healthy` |
//! | `marketing-touch` | [`MarketingTouchService`] | `query`, `report` |
//! | `off-peak-task` | [`OffPeakTaskService`] | 11 methods (`createTask`, `cancelTask`, `pauseTask`, `continueTask`, `deleteTask`, `deleteHistory`, `updateTask`, `list`, `get`, `getCodingPlanSupport`, `getTakeNumberAvailability`) |
//! | `prompt-attachment-transfer` | [`PromptAttachmentTransferService`] | `stage`, `adopt`, `cancel`, `cleanup` + `onDynamicProgress` |
//! | `voice-input` | [`VoiceInputService`] | `start`, `sendAudio`, `finish`, `cancel` + `onEvent` |
//! | `cua-permission` | [`CuaPermissionService`] | `getStatus`, `restartHelper` |
//! | `cua-pip-session` | [`CuaPipSessionService`] | `dispose`, `publishFocus`, `publishLifecycle` |

pub mod cloud_content;
pub mod cua_permission;
pub mod cua_pip_session;
pub mod error;
pub mod highspeed;
pub mod http;
pub mod marketing_touch;
pub mod model_selection;
pub mod off_peak;
pub mod prompt_attachment_transfer;
pub mod util;
pub mod voice_input;
pub mod wire;

use std::sync::Arc;

use witcode_rpc::ChannelServer;
use witcode_shared::channels::service_channels;

pub use cloud_content::{
    register_cloud_content_channel, validate_content_bundle_path, CloudContentBundle,
    CloudContentChannel, CloudContentPrepareResult, CloudContentService,
    CloudContentServiceOptions, LeaseResourceServer, CACHE_LIMIT as CONTENT_BUNDLE_CACHE_LIMIT,
    EXPANDED_LIMIT as CONTENT_BUNDLE_EXPANDED_LIMIT, ZIP_LIMIT as CONTENT_BUNDLE_ZIP_LIMIT,
};
pub use cua_permission::{
    register_cua_permission_channel, CuaPermissionBackend, CuaPermissionBackendOutcome,
    CuaPermissionBackendStatus, CuaPermissionChannel, CuaPermissionQuery,
    CuaPermissionRestartParams, CuaPermissionRestartResult, CuaPermissionService,
    CuaPermissionServiceOptions, CuaPermissionState, CuaPermissionStatusAvailable,
    CuaPermissionStatusResult, CuaPermissionStatusUnavailable,
};
pub use cua_pip_session::{
    register_cua_pip_session_channel, CuaPipSessionBackend, CuaPipSessionChannel,
    CuaPipSessionService, CuaPipSessionServiceOptions, PipSessionEvent, PipTurnOutcome,
};
pub use error::{ServiceError, ServiceResult};
pub use highspeed::{
    build_highspeed_coding_plan_auth_headers, build_highspeed_turn_execution,
    parse_highspeed_draw_response, parse_highspeed_healthy_response,
    register_highspeed_card_channel, resolve_highspeed_draw_provider_id,
    resolve_highspeed_provider_id, HealthyIdentityResolver, HighspeedCardApi, HighspeedCardChannel,
    HighspeedCardService, HighspeedCardServiceOptions, HighspeedCardSnapshot, HighspeedCardUsage,
    HighspeedDrawData, HighspeedDrawRequest, HighspeedDrawResponse, HighspeedFallbackRule,
    HighspeedHeaderProvider, HighspeedHealthyIdentity, HighspeedInferenceAuth,
    HighspeedInferenceMode, HighspeedPrepareFallbackReason, HighspeedPrepareTurnParams,
    HighspeedPrepareTurnResult, HighspeedRequestAuth, HighspeedSelectionFallback,
    HighspeedServiceSnapshot, HighspeedServiceTransport, HighspeedTurnExecution,
    HttpHighspeedTransport, HttpHighspeedTransportOptions, InferenceAuthResolver,
    ModelCoveredResolver,
};
pub use marketing_touch::assets::{MarketingAsset, MarketingAssetRegistry};
pub use marketing_touch::{
    parse_marketing_touch_response, register_marketing_touch_channel, MarketingDeviceMidProvider,
    MarketingReportAction, MarketingReportInput, MarketingSnapshotHook, MarketingTokenProvider,
    MarketingTouchChannel, MarketingTouchService, MarketingTouchServiceOptions,
    MarketingTouchSnapshot, SUPPORTED_LOCALES,
};
pub use model_selection::{ModelSelection, ModelSelectionOptions};
pub use off_peak::{
    register_off_peak_task_channel, CreateTaskOptions, HttpOffPeakServerClient,
    HttpOffPeakServerClientOptions, MarkTerminalOptions, OffPeakBatchStatusResult,
    OffPeakCodingPlanSupport, OffPeakCodingPlanSupportResolver, OffPeakCreateParams,
    OffPeakCredentials, OffPeakModelSelectionIssue, OffPeakModelSelectionQuery,
    OffPeakModelSelectionResolver, OffPeakPrepareProjectExecution, OffPeakProjectExecutionSnapshot,
    OffPeakSchedulerWakeHook, OffPeakServerClient, OffPeakStopRunningTaskHook,
    OffPeakStopRunningTaskParams, OffPeakTakeNumberAvailability, OffPeakTakeTicketResult,
    OffPeakTask, OffPeakTaskChannel, OffPeakTaskCreateFailure, OffPeakTaskCreateResult,
    OffPeakTaskCreateSuccess, OffPeakTaskRepo, OffPeakTaskService, OffPeakTaskServiceOptions,
    OffPeakTaskStatus, OffPeakTasksChangedHook, OffPeakTelemetryProviderNameResolver,
    OffPeakTicketState, OffPeakTicketStatusEntry, OffPeakUpdateParams, SchedulingSnapshotPatch,
};
pub use prompt_attachment_transfer::{
    register_prompt_attachment_transfer_channel, PromptAttachmentRemoteBackend,
    PromptAttachmentScope, PromptAttachmentStageParams, PromptAttachmentStageResult,
    PromptAttachmentTransferChannel, PromptAttachmentTransferPhase,
    PromptAttachmentTransferProgress, PromptAttachmentTransferService,
    PromptAttachmentTransferServiceOptions, PromptAttachmentUploadHandle,
    PromptAttachmentUploadMetadata,
};
pub use voice_input::{
    map_asr_error_code, register_voice_input_channel, VoiceBackendConnection, VoiceBackendEvent,
    VoiceInputBackend, VoiceInputBackendSession, VoiceInputChannel, VoiceInputErrorCode,
    VoiceInputEvent, VoiceInputLanguage, VoiceInputOpenParams, VoiceInputService,
};
pub use wire::{args_from_value, event_not_found, json_to_value, method_not_found, value_to_json};

/// All eight services bundled for [`register_all`].
#[derive(Clone)]
pub struct MiscServices {
    pub cloud_content: Arc<CloudContentService>,
    pub highspeed_card: Arc<HighspeedCardService>,
    pub marketing_touch: Arc<MarketingTouchService>,
    pub off_peak_task: Arc<OffPeakTaskService>,
    pub prompt_attachment_transfer: Arc<PromptAttachmentTransferService>,
    pub voice_input: Arc<VoiceInputService>,
    pub cua_permission: Arc<CuaPermissionService>,
    pub cua_pip_session: Arc<CuaPipSessionService>,
}

impl MiscServices {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cloud_content: Arc<CloudContentService>,
        highspeed_card: Arc<HighspeedCardService>,
        marketing_touch: Arc<MarketingTouchService>,
        off_peak_task: Arc<OffPeakTaskService>,
        prompt_attachment_transfer: Arc<PromptAttachmentTransferService>,
        voice_input: Arc<VoiceInputService>,
        cua_permission: Arc<CuaPermissionService>,
        cua_pip_session: Arc<CuaPipSessionService>,
    ) -> Self {
        Self {
            cloud_content,
            highspeed_card,
            marketing_touch,
            off_peak_task,
            prompt_attachment_transfer,
            voice_input,
            cua_permission,
            cua_pip_session,
        }
    }
}

/// Registers all eight channels on `server`.
pub fn register_all<C: Send + Sync + 'static>(server: &ChannelServer<C>, services: &MiscServices) {
    register_cloud_content_channel(server, Arc::clone(&services.cloud_content));
    register_highspeed_card_channel(server, Arc::clone(&services.highspeed_card));
    register_marketing_touch_channel(server, Arc::clone(&services.marketing_touch));
    register_off_peak_task_channel(server, Arc::clone(&services.off_peak_task));
    register_prompt_attachment_transfer_channel(
        server,
        Arc::clone(&services.prompt_attachment_transfer),
    );
    register_voice_input_channel(server, Arc::clone(&services.voice_input));
    register_cua_permission_channel(server, Arc::clone(&services.cua_permission));
    register_cua_pip_session_channel(server, Arc::clone(&services.cua_pip_session));
}

/// Channel names implemented by this crate.
pub fn implemented_channel_names() -> [&'static str; 8] {
    [
        service_channels::CLOUD_CONTENT,
        service_channels::HIGHSPEED_CARD,
        service_channels::MARKETING_TOUCH,
        service_channels::OFF_PEAK_TASK,
        service_channels::PROMPT_ATTACHMENT_TRANSFER,
        service_channels::VOICE_INPUT,
        service_channels::CUA_PERMISSION,
        service_channels::CUA_PIP_SESSION,
    ]
}
