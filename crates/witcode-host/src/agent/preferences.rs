//! Session runtime preferences snapshotted from `witcode-settings`.
//!
//! Upstream (`resolveSessionRuntimePreferences`) snapshots the four agent
//! behaviour settings **when a session is first activated in this process**:
//! an already-active session keeps the values it started with, while new
//! sessions and sessions restored after a restart pick up the latest settings.
//! Subagent sessions inherit their parent session's snapshot.
//!
//! `replyLanguage` (`reply_language`) is intentionally **not** snapshotted:
//! it is read from the latest settings on every turn so changing the reply
//! language takes effect for existing sessions on their next turn (subagent
//! children pick up the same global preference).
//!
//! A settings read failure never blocks a turn: it is logged as a warning and
//! the schema defaults (or the session's snapshotted reply language) are used
//! instead.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Map, Value};

/// `toolSearchMode` values (upstream `TOOL_SEARCH_MODES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolSearchMode {
    /// Every tool is provided up front (current/legacy behavior).
    #[default]
    Off,
    /// Deferrable MCP tools are hidden until discovered through `ToolSearch`.
    Local,
    /// Native provider tool search when available, otherwise `Local`. No
    /// provider currently advertises native support, so this behaves as
    /// `Local`.
    Auto,
}

impl ToolSearchMode {
    /// Parses a persisted `toolSearchMode` value. Unknown/malformed values
    /// fall back to [`ToolSearchMode::Off`] (schema default).
    pub fn from_value(value: Option<&Value>) -> Self {
        match value.and_then(Value::as_str).map(str::trim) {
            Some(mode) if mode.eq_ignore_ascii_case("local") => Self::Local,
            Some(mode) if mode.eq_ignore_ascii_case("auto") => Self::Auto,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Local => "local",
            Self::Auto => "auto",
        }
    }

    /// True when deferrable MCP tool contracts must be withheld from the
    /// model-visible tool list (both `local` and `auto`).
    pub fn defers_mcp_tools(self) -> bool {
        matches!(self, Self::Local | Self::Auto)
    }
}

/// Snapshot of the four Agent behaviour settings plus the live reply
/// language preference for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRuntimePreferences {
    pub tool_search_mode: ToolSearchMode,
    /// `nativeSearchEnhancementsEnabled`; `false` degrades `Grep` to a basic
    /// literal search.
    pub native_search_enhancements: bool,
    /// `totalTokensReminderEnabled`; advisory `<total_tokens>` reminder.
    pub total_tokens_reminder: bool,
    /// `agentAlwaysBackgroundEnabled`; subagent launches always run in the
    /// background even when the model asked for the foreground.
    pub agent_always_background: bool,
    /// `replyLanguage`; trimmed non-empty user preference for the reply
    /// language (`None` = follow the conversation language).
    pub reply_language: Option<String>,
}

impl Default for SessionRuntimePreferences {
    fn default() -> Self {
        // Mirrors the `witcode-settings` schema defaults.
        Self {
            tool_search_mode: ToolSearchMode::Off,
            native_search_enhancements: true,
            total_tokens_reminder: false,
            agent_always_background: true,
            reply_language: None,
        }
    }
}

impl SessionRuntimePreferences {
    /// Parses the preferences from a settings map. Missing keys use the
    /// defaults; malformed values fall back to the default for that key
    /// (never panics).
    pub fn from_settings(settings: &Map<String, Value>) -> Self {
        let defaults = Self::default();
        let bool_setting = |key: &str, fallback: bool| -> bool {
            match settings.get(key) {
                Some(Value::Bool(value)) => *value,
                _ => fallback,
            }
        };
        Self {
            tool_search_mode: ToolSearchMode::from_value(settings.get("toolSearchMode")),
            native_search_enhancements: bool_setting(
                "nativeSearchEnhancementsEnabled",
                defaults.native_search_enhancements,
            ),
            total_tokens_reminder: bool_setting(
                "totalTokensReminderEnabled",
                defaults.total_tokens_reminder,
            ),
            agent_always_background: bool_setting(
                "agentAlwaysBackgroundEnabled",
                defaults.agent_always_background,
            ),
            reply_language: Self::parse_reply_language(settings.get("replyLanguage")),
        }
    }

    fn parse_reply_language(value: Option<&Value>) -> Option<String> {
        value
            .and_then(Value::as_str)
            .and_then(witcode_agent::context::sanitize_reply_language)
    }
}

/// Source of session runtime preferences. Implemented by
/// `witcode_settings::SettingService`; tests inject countable fakes.
#[async_trait]
pub trait SessionPreferencesSource: Send + Sync {
    async fn read_session_runtime_preferences(&self) -> Result<SessionRuntimePreferences, String>;

    /// Reads the latest `replyLanguage` preference (per turn, not snapshotted).
    /// The default reuses `read_session_runtime_preferences`; sources that can
    /// read it without a full snapshot should override this.
    async fn read_reply_language(&self) -> Result<Option<String>, String> {
        Ok(self
            .read_session_runtime_preferences()
            .await?
            .reply_language)
    }
}

#[async_trait]
impl SessionPreferencesSource for witcode_settings::SettingService {
    async fn read_session_runtime_preferences(&self) -> Result<SessionRuntimePreferences, String> {
        let settings = self.get().await.map_err(|error| error.to_string())?;
        Ok(SessionRuntimePreferences::from_settings(&settings))
    }

    async fn read_reply_language(&self) -> Result<Option<String>, String> {
        let settings = self.get().await.map_err(|error| error.to_string())?;
        Ok(SessionRuntimePreferences::parse_reply_language(
            settings.get("replyLanguage"),
        ))
    }
}

/// Per-session snapshot cache: one settings read per session's first
/// activation; children inherit the parent's snapshot without another read.
pub(crate) struct SessionPreferencesCache {
    override_preferences: Option<SessionRuntimePreferences>,
    source: Option<Arc<dyn SessionPreferencesSource>>,
    snapshots: Mutex<HashMap<String, SessionRuntimePreferences>>,
    read_lock: tokio::sync::Mutex<()>,
}

impl SessionPreferencesCache {
    pub(crate) fn new(
        override_preferences: Option<SessionRuntimePreferences>,
        source: Option<Arc<dyn SessionPreferencesSource>>,
    ) -> Self {
        Self {
            override_preferences,
            source,
            snapshots: Mutex::new(HashMap::new()),
            read_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Returns the session's snapshot, creating it on first activation.
    ///
    /// Resolution order: explicit override > existing snapshot > parent
    /// snapshot (subagent inheritance) > settings read > defaults. Locking
    /// happens before the async read; concurrent first turns of the same
    /// session therefore share exactly one snapshot.
    pub(crate) async fn preferences_for(
        &self,
        session_id: &str,
        parent_session_id: Option<&str>,
    ) -> SessionRuntimePreferences {
        if let Some(override_preferences) = &self.override_preferences {
            return override_preferences.clone();
        }
        if let Some(snapshot) = self.snapshot(session_id) {
            return snapshot;
        }
        if let Some(parent_session_id) = parent_session_id {
            if let Some(parent_snapshot) = self.snapshot(parent_session_id) {
                return self.insert(session_id, parent_snapshot);
            }
        }
        let _guard = self.read_lock.lock().await;
        if let Some(snapshot) = self.snapshot(session_id) {
            return snapshot;
        }
        // Re-check inheritance after acquiring the read lock: the parent's
        // snapshot may have been created while this child waited.
        if let Some(parent_session_id) = parent_session_id {
            if let Some(parent_snapshot) = self.snapshot(parent_session_id) {
                return self.insert(session_id, parent_snapshot);
            }
        }
        let preferences = match &self.source {
            Some(source) => match source.read_session_runtime_preferences().await {
                Ok(preferences) => preferences,
                Err(error) => {
                    tracing::warn!(
                        session_id = %session_id,
                        error = %error,
                        "failed to read session runtime preferences; using defaults for this session"
                    );
                    SessionRuntimePreferences::default()
                }
            },
            None => SessionRuntimePreferences::default(),
        };
        self.insert(session_id, preferences)
    }

    pub(crate) fn snapshot(&self, session_id: &str) -> Option<SessionRuntimePreferences> {
        self.snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
    }

    /// Reads the latest reply language for a turn. This preference is not
    /// snapshotted: an existing session picks up setting changes on its next
    /// turn, and subagent children read the same global setting. When the
    /// settings read fails, the session/parent snapshot (or `None`) is used so
    /// the turn is never blocked.
    pub(crate) async fn reply_language_for(
        &self,
        session_id: &str,
        parent_session_id: Option<&str>,
    ) -> Option<String> {
        if let Some(override_preferences) = &self.override_preferences {
            return override_preferences.reply_language.clone();
        }
        let snapshot_language = || {
            self.snapshot(session_id)
                .and_then(|preferences| preferences.reply_language)
                .or_else(|| {
                    parent_session_id.and_then(|parent| {
                        self.snapshot(parent)
                            .and_then(|preferences| preferences.reply_language)
                    })
                })
        };
        match &self.source {
            Some(source) => match source.read_reply_language().await {
                Ok(language) => language,
                Err(error) => {
                    tracing::warn!(
                        session_id = %session_id,
                        error = %error,
                        "failed to read reply language preference; using the session snapshot"
                    );
                    snapshot_language()
                }
            },
            None => snapshot_language(),
        }
    }

    fn insert(
        &self,
        session_id: &str,
        preferences: SessionRuntimePreferences,
    ) -> SessionRuntimePreferences {
        self.snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_string(), preferences.clone());
        preferences
    }

    /// Whether subagent launches of `session_id` must be forced into the
    /// background. Unknown sessions use the schema default (`true`).
    pub(crate) fn agent_always_background(&self, session_id: &str) -> bool {
        if let Some(override_preferences) = &self.override_preferences {
            return override_preferences.agent_always_background;
        }
        self.snapshot(session_id)
            .unwrap_or_default()
            .agent_always_background
    }

    /// Drops a released/closed session's snapshot.
    pub(crate) fn forget_session(&self, session_id: &str) {
        self.snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    #[test]
    fn defaults_match_settings_schema() {
        assert_eq!(
            SessionRuntimePreferences::default(),
            SessionRuntimePreferences {
                tool_search_mode: ToolSearchMode::Off,
                native_search_enhancements: true,
                total_tokens_reminder: false,
                agent_always_background: true,
                reply_language: None,
            }
        );
    }

    #[test]
    fn parses_reply_language_and_rejects_invalid_values() {
        let settings = json!({ "replyLanguage": "  简体中文  " });
        let preferences =
            SessionRuntimePreferences::from_settings(settings.as_object().expect("object"));
        assert_eq!(preferences.reply_language.as_deref(), Some("简体中文"));

        for invalid in [
            json!({ "replyLanguage": "" }),
            json!({ "replyLanguage": "   " }),
            json!({ "replyLanguage": 42 }),
            json!({ "replyLanguage": null }),
            json!({ "replyLanguage": "bad\nline" }),
            json!({ "replyLanguage": "a".repeat(257) }),
        ] {
            let preferences =
                SessionRuntimePreferences::from_settings(invalid.as_object().expect("object"));
            assert_eq!(preferences.reply_language, None, "input: {invalid}");
        }
    }

    #[test]
    fn parses_valid_values_and_falls_back_on_invalid_ones() {
        let settings: Map<String, Value> = json!({
            "toolSearchMode": "local",
            "nativeSearchEnhancementsEnabled": false,
            "totalTokensReminderEnabled": true,
            "agentAlwaysBackgroundEnabled": false,
        })
        .as_object()
        .cloned()
        .unwrap();
        let preferences = SessionRuntimePreferences::from_settings(&settings);
        assert_eq!(preferences.tool_search_mode, ToolSearchMode::Local);
        assert!(!preferences.native_search_enhancements);
        assert!(preferences.total_tokens_reminder);
        assert!(!preferences.agent_always_background);

        let auto_settings = json!({"toolSearchMode": " AUTO "});
        let auto =
            SessionRuntimePreferences::from_settings(auto_settings.as_object().expect("object"));
        assert_eq!(auto.tool_search_mode, ToolSearchMode::Auto);
        assert!(auto.tool_search_mode.defers_mcp_tools());

        let invalid_settings = json!({
            "toolSearchMode": "sometimes",
            "nativeSearchEnhancementsEnabled": "yes",
            "totalTokensReminderEnabled": 1,
            "agentAlwaysBackgroundEnabled": null,
        });
        let invalid =
            SessionRuntimePreferences::from_settings(invalid_settings.as_object().expect("object"));
        assert_eq!(invalid, SessionRuntimePreferences::default());

        assert_eq!(
            SessionRuntimePreferences::from_settings(&Map::new()),
            SessionRuntimePreferences::default()
        );
    }

    struct CountingSource {
        reads: AtomicUsize,
        preferences: SessionRuntimePreferences,
    }

    #[async_trait]
    impl SessionPreferencesSource for CountingSource {
        async fn read_session_runtime_preferences(
            &self,
        ) -> Result<SessionRuntimePreferences, String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(self.preferences.clone())
        }
    }

    #[tokio::test]
    async fn snapshot_is_read_once_per_session_and_children_inherit_it() {
        let source = Arc::new(CountingSource {
            reads: AtomicUsize::new(0),
            preferences: SessionRuntimePreferences {
                tool_search_mode: ToolSearchMode::Local,
                native_search_enhancements: false,
                total_tokens_reminder: true,
                agent_always_background: false,
                reply_language: Some("简体中文".to_string()),
            },
        });
        let cache = SessionPreferencesCache::new(None, Some(source.clone()));

        let first = cache.preferences_for("sis-1", None).await;
        let second = cache.preferences_for("sis-1", None).await;
        assert_eq!(first, second);
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);

        // A child inherits the parent's snapshot without another read.
        let child = cache.preferences_for("sis-child", Some("sis-1")).await;
        assert_eq!(child, first);
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);

        // A different session gets its own read.
        let other = cache.preferences_for("sis-2", None).await;
        assert_eq!(other, first);
        assert_eq!(source.reads.load(Ordering::SeqCst), 2);
        assert!(!cache.agent_always_background("sis-1"));
    }

    struct FailingSource;

    #[async_trait]
    impl SessionPreferencesSource for FailingSource {
        async fn read_session_runtime_preferences(
            &self,
        ) -> Result<SessionRuntimePreferences, String> {
            Err("settings backend unavailable".to_string())
        }
    }

    #[tokio::test]
    async fn settings_read_failure_uses_defaults_without_failing() {
        let cache = SessionPreferencesCache::new(None, Some(Arc::new(FailingSource)));
        assert_eq!(
            cache.preferences_for("sis-fail", None).await,
            SessionRuntimePreferences::default()
        );
        assert!(cache.agent_always_background("sis-fail"));
    }

    #[tokio::test]
    async fn override_wins_and_unknown_sessions_use_schema_default() {
        let cache = SessionPreferencesCache::new(
            Some(SessionRuntimePreferences {
                agent_always_background: false,
                ..SessionRuntimePreferences::default()
            }),
            None,
        );
        assert!(!cache.agent_always_background("anything"));
        assert!(
            !cache
                .preferences_for("anything", None)
                .await
                .agent_always_background
        );

        let defaults_cache = SessionPreferencesCache::new(None, None);
        assert!(defaults_cache.agent_always_background("unknown"));
        assert_eq!(
            defaults_cache.preferences_for("unknown", None).await,
            SessionRuntimePreferences::default()
        );
    }

    struct MutableReplyLanguageSource {
        reply_language: Mutex<Option<String>>,
        fail_reply_language: std::sync::atomic::AtomicBool,
        reads: AtomicUsize,
    }

    #[async_trait]
    impl SessionPreferencesSource for MutableReplyLanguageSource {
        async fn read_session_runtime_preferences(
            &self,
        ) -> Result<SessionRuntimePreferences, String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(SessionRuntimePreferences {
                reply_language: self
                    .reply_language
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
                ..SessionRuntimePreferences::default()
            })
        }

        async fn read_reply_language(&self) -> Result<Option<String>, String> {
            if self
                .fail_reply_language
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err("settings backend unavailable".to_string());
            }
            Ok(self
                .reply_language
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone())
        }
    }

    impl MutableReplyLanguageSource {
        fn new(reply_language: Option<&str>) -> Self {
            Self {
                reply_language: Mutex::new(reply_language.map(str::to_string)),
                fail_reply_language: std::sync::atomic::AtomicBool::new(false),
                reads: AtomicUsize::new(0),
            }
        }

        fn set(&self, reply_language: Option<&str>) {
            *self
                .reply_language
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                reply_language.map(str::to_string);
        }
    }

    #[tokio::test]
    async fn reply_language_is_read_live_per_turn_for_existing_and_child_sessions() {
        let source = Arc::new(MutableReplyLanguageSource::new(Some("简体中文")));
        let cache = SessionPreferencesCache::new(None, Some(source.clone()));

        // First activation snapshots the behaviour prefs including the then
        // current reply language.
        let snapshot = cache.preferences_for("sis-1", None).await;
        assert_eq!(snapshot.reply_language.as_deref(), Some("简体中文"));
        assert_eq!(
            cache.reply_language_for("sis-1", None).await.as_deref(),
            Some("简体中文")
        );

        // Changing the setting mid-session is observed on the next turn, while
        // the behaviour snapshot stays unchanged.
        source.set(Some("English"));
        assert_eq!(
            cache.reply_language_for("sis-1", None).await.as_deref(),
            Some("English")
        );
        assert_eq!(
            cache
                .preferences_for("sis-1", None)
                .await
                .reply_language
                .as_deref(),
            Some("简体中文")
        );
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);

        // Subagent children read the same live preference.
        assert_eq!(
            cache
                .reply_language_for("sis-child", Some("sis-1"))
                .await
                .as_deref(),
            Some("English")
        );

        // Clearing the setting is observed as well (no stale fallback).
        source.set(None);
        assert_eq!(cache.reply_language_for("sis-1", None).await, None);
    }

    #[tokio::test]
    async fn reply_language_falls_back_to_snapshot_when_read_fails() {
        let source = Arc::new(MutableReplyLanguageSource::new(Some("简体中文")));
        let cache = SessionPreferencesCache::new(None, Some(source.clone()));
        cache.preferences_for("sis-1", None).await;
        source
            .fail_reply_language
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            cache.reply_language_for("sis-1", None).await.as_deref(),
            Some("简体中文")
        );

        // Overrides win without consulting the source.
        let override_cache = SessionPreferencesCache::new(
            Some(SessionRuntimePreferences {
                reply_language: Some("日本語".to_string()),
                ..SessionRuntimePreferences::default()
            }),
            Some(source),
        );
        assert_eq!(
            override_cache
                .reply_language_for("sis-any", None)
                .await
                .as_deref(),
            Some("日本語")
        );
    }
}
