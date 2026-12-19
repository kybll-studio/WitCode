//! `onboarding-record` channel service implementation (upstream
//! `IOnboardingRecordService`) plus local usage evidence helpers.

pub mod evidence;
pub mod record;
pub mod service;

pub use record::{
    parse_decision, parse_record_entry, parse_record_file, OnboardingDecision,
    OnboardingRecordEntry, OnboardingRecordFile, OnboardingSettingsSyncPatch,
};
pub use service::{
    always_existing_local_task, no_existing_local_task, static_user_id, HasExistingLocalTaskFn,
    HasExistingLocalTaskFuture, LoadUserIdFn, LoadUserIdFuture, OnboardingRecordService,
    OnboardingRecordServiceOptions,
};
