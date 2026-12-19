//! ContextBuilder ported from `core/src/context/builder.ts`.

use crate::context::sections::{
    build_cli_prefix_section, build_context_management_section, build_current_date_section,
    build_desktop_context_section, build_dynamic_behavior_section, build_environment_sections,
    build_finishing_work_section, build_git_system_context_section, build_identity_section,
    build_memory_notes_section, build_memory_section, build_reply_language_section,
    build_request_user_context_section, build_session_guidance_section, build_total_tokens_section,
    build_workflow_actor_identity_section, ACTIVE_PROJECT_MEMORY_RETRIEVAL_BRANCH,
};
use crate::context::{
    create_section, estimate_tokens, ContextBuildResult, ContextBuilderConfig, ContextCacheHint,
    ContextInjectionTarget, ContextMetaUserAttachment, ContextMetaUserAttachmentSource,
    ContextSection, ContextSource, InstructionFile, PresentationSurface,
};
use crate::error::{CoreError, CoreResult};
use crate::types::{ModelCacheControl, ModelInputMessage};

/// Input for `ContextBuilder::add_section`.
#[derive(Debug, Clone)]
pub struct CustomSection {
    pub name: String,
    pub source: ContextSource,
    pub content: String,
    pub injection_target: Option<ContextInjectionTarget>,
    pub cache_hint: Option<ContextCacheHint>,
    pub instruction_files: Option<Vec<InstructionFile>>,
}

impl CustomSection {
    pub fn new(name: impl Into<String>, source: ContextSource, content: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            source,
            content: content.into(),
            injection_target: None,
            cache_hint: None,
            instruction_files: None,
        }
    }

    pub fn with_injection_target(mut self, target: ContextInjectionTarget) -> Self {
        self.injection_target = Some(target);
        self
    }

    pub fn with_cache_hint(mut self, cache_hint: ContextCacheHint) -> Self {
        self.cache_hint = Some(cache_hint);
        self
    }
}

/// Sources announced by the runtime (environment/model/date/desktop) are not
/// folded into `metaUserAttachments`.
const RUNTIME_ANNOUNCED_SOURCES: [ContextSource; 4] = [
    ContextSource::EnvInfo,
    ContextSource::DesktopContext,
    ContextSource::Model,
    ContextSource::CurrentDate,
];

/// Upstream `ContextBuilder`.
#[derive(Debug, Clone)]
pub struct ContextBuilder {
    config: ContextBuilderConfig,
    custom_sections: Vec<ContextSection>,
}

impl ContextBuilder {
    pub fn new(config: ContextBuilderConfig) -> Self {
        Self {
            config,
            custom_sections: Vec::new(),
        }
    }

    pub fn config(&self) -> &ContextBuilderConfig {
        &self.config
    }

    pub fn set_env_info(&mut self, env_info: crate::context::EnvInfo) -> &mut Self {
        self.config.env_info = env_info;
        self
    }

    /// Add a custom section (defaults to system + dynamic).
    pub fn add_section(&mut self, input: CustomSection) -> &mut Self {
        let injection_target = input
            .injection_target
            .unwrap_or(ContextInjectionTarget::System);
        let cache_hint = input.cache_hint.unwrap_or(ContextCacheHint::Dynamic);
        let mut section = create_section(
            input.name,
            input.source,
            injection_target,
            cache_hint,
            input.content,
        );
        section.instruction_files = input.instruction_files;
        self.custom_sections.push(section);
        self
    }

    /// Build context sections, ordered system messages and meta user
    /// attachments. Returns a configuration error when `workflowActor` and a
    /// non-blank `customSystemPrompt` are both present (mutually exclusive).
    pub fn build(&self) -> CoreResult<ContextBuildResult> {
        let mut sections: Vec<ContextSection> = Vec::new();
        let active_output_style = self
            .config
            .output_style
            .as_ref()
            .filter(|style| !style.prompt.trim().is_empty());
        let custom_system_prompt = self.config.custom_system_prompt.as_deref();
        let has_custom_system_prompt = custom_system_prompt
            .map(|prompt| !prompt.trim().is_empty())
            .unwrap_or(false);
        let workflow_actor = self.config.workflow_actor.as_ref();
        if workflow_actor.is_some() && has_custom_system_prompt {
            return Err(CoreError::configuration(
                "ContextBuilder: workflowActor and customSystemPrompt are mutually exclusive",
            ));
        }
        let is_workflow_actor = workflow_actor.is_some();
        let mid_conversation_system = self.config.mid_conversation_system.unwrap_or(true);

        // 1. CLI / product prefix (workflow actors skip the interactive prefix).
        if !is_workflow_actor {
            sections.push(build_cli_prefix_section());
        }

        // 2. Stable agent behavior or custom prompt body.
        if has_custom_system_prompt {
            let content = format!("\n{}", custom_system_prompt.unwrap_or(""));
            sections.push(create_section(
                "Custom System Prompt",
                ContextSource::CustomSystemPrompt,
                ContextInjectionTarget::System,
                ContextCacheHint::Stable,
                content,
            ));
        } else if let Some(actor) = workflow_actor {
            sections.push(build_workflow_actor_identity_section(
                actor,
                mid_conversation_system,
            ));
        } else {
            sections.push(build_identity_section(
                active_output_style,
                mid_conversation_system,
            ));
        }

        // 2b. Reply-language preference: always applied, including custom
        // system prompts and workflow actors, so prose never drifts language.
        if let Some(section) = build_reply_language_section(self.config.reply_language.as_deref()) {
            sections.push(section);
        }

        // Environment and model are runtime announcements (meta_user).
        let environment_sections = build_environment_sections(
            &self.config.env_info,
            self.config.model.as_ref(),
            &self.config.additional_directories,
        );

        // 3. Dynamic system context.
        if !has_custom_system_prompt {
            if !is_workflow_actor
                && self.config.presentation_surface == Some(PresentationSurface::WitcodeDesktop)
            {
                sections.push(build_desktop_context_section(
                    self.config.gen_ui_output_directory.is_some(),
                ));
            }
            if !is_workflow_actor {
                sections.push(build_dynamic_behavior_section());
            }
            let session_guidance = if is_workflow_actor {
                None
            } else {
                let has_skills = self
                    .config
                    .skills
                    .as_ref()
                    .is_some_and(|outcome| !outcome.skills.is_empty());
                build_session_guidance_section(&self.config.guidance_tool_names, has_skills)
            };
            if let Some(section) = session_guidance {
                sections.push(section);
            }
            if let Some(section) = build_memory_section(
                self.config.memory_root.as_deref(),
                ACTIVE_PROJECT_MEMORY_RETRIEVAL_BRANCH,
            ) {
                sections.push(section);
            }
            sections.extend(environment_sections.iter().cloned());
            sections.push(build_context_management_section());
            if !is_workflow_actor {
                sections.push(build_finishing_work_section());
                sections.push(build_memory_notes_section());
            }
            if let Some(section) = build_total_tokens_section(self.config.total_tokens_reminder) {
                sections.push(section);
            }
            if let Some(section) = build_git_system_context_section(&self.config.env_info) {
                sections.push(section);
            }
        } else {
            sections.extend(environment_sections.iter().cloned());
        }

        // 4. Skill listing is rendered by the runtime's skills_listing collector,
        // not by the context builder.
        // 5. Meta user context (instructions / project memory), then current date.
        if let Some(section) = build_request_user_context_section(
            self.config.user_instructions.as_ref(),
            self.config.memory_index_content.as_deref(),
            self.config.memory_root.as_deref(),
        ) {
            sections.push(section);
        }
        if let Some(section) = build_current_date_section(self.config.current_date.as_deref()) {
            sections.push(section);
        }

        // 6. Custom sections.
        sections.extend(self.custom_sections.iter().cloned());

        let ordered_sections = order_sections_for_injection(&sections);
        let total_chars = ordered_sections.iter().map(|section| section.chars).sum();
        let total_tokens = ordered_sections.iter().map(|section| section.tokens).sum();
        let system_messages = assemble_system_messages(&ordered_sections);
        let meta_user_attachments = build_meta_user_attachments(&ordered_sections);

        Ok(ContextBuildResult {
            sections: ordered_sections,
            total_chars,
            total_tokens,
            system_messages,
            meta_user_attachments,
        })
    }
}

/// Upstream `createContextBuilder`.
pub fn create_context_builder(config: ContextBuilderConfig) -> ContextBuilder {
    ContextBuilder::new(config)
}

fn order_sections_for_injection(sections: &[ContextSection]) -> Vec<ContextSection> {
    let mut ordered = Vec::with_capacity(sections.len());
    ordered.extend(
        sections
            .iter()
            .filter(|section| {
                section.injection_target == ContextInjectionTarget::System
                    && section.cache_hint == ContextCacheHint::Stable
            })
            .cloned(),
    );
    ordered.extend(
        sections
            .iter()
            .filter(|section| {
                section.injection_target == ContextInjectionTarget::System
                    && section.cache_hint == ContextCacheHint::Dynamic
            })
            .cloned(),
    );
    ordered.extend(
        sections
            .iter()
            .filter(|section| {
                section.injection_target == ContextInjectionTarget::MetaUser
                    && section.cache_hint == ContextCacheHint::Stable
            })
            .cloned(),
    );
    ordered.extend(
        sections
            .iter()
            .filter(|section| {
                section.injection_target == ContextInjectionTarget::MetaUser
                    && section.cache_hint == ContextCacheHint::Dynamic
            })
            .cloned(),
    );
    ordered
}

fn build_section_content(sections: &[&ContextSection]) -> String {
    sections
        .iter()
        .map(|section| section.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn assemble_system_messages(sections: &[ContextSection]) -> Vec<ModelInputMessage> {
    let mut messages = Vec::new();
    let cli_prefix_sections: Vec<&ContextSection> = sections
        .iter()
        .filter(|section| {
            section.injection_target == ContextInjectionTarget::System
                && section.source == ContextSource::CliPrefix
        })
        .collect();
    let cli_prefix_content = build_section_content(&cli_prefix_sections);
    if !cli_prefix_content.is_empty() {
        messages.push(ModelInputMessage::system(cli_prefix_content));
    }

    let stable_sections: Vec<&ContextSection> = sections
        .iter()
        .filter(|section| {
            section.injection_target == ContextInjectionTarget::System
                && section.cache_hint == ContextCacheHint::Stable
                && section.source != ContextSource::CliPrefix
        })
        .collect();
    let stable_body_content = build_section_content(&stable_sections);
    if !stable_body_content.is_empty() {
        messages.push(
            ModelInputMessage::system(stable_body_content)
                .with_cache_control(ModelCacheControl::ephemeral()),
        );
    }

    let dynamic_sections: Vec<&ContextSection> = sections
        .iter()
        .filter(|section| {
            section.injection_target == ContextInjectionTarget::System
                && section.cache_hint == ContextCacheHint::Dynamic
        })
        .collect();
    let dynamic_system_content = build_section_content(&dynamic_sections);
    if !dynamic_system_content.is_empty() {
        messages.push(
            ModelInputMessage::system(format!("\n\n{dynamic_system_content}"))
                .with_cache_control(ModelCacheControl::ephemeral()),
        );
    }
    messages
}

fn attachment_source_mapping(source: ContextSource) -> ContextMetaUserAttachmentSource {
    match source {
        ContextSource::SessionContext => ContextMetaUserAttachmentSource::SessionContext,
        _ => ContextMetaUserAttachmentSource::ContextPrefix,
    }
}

/// Upstream `buildMetaUserAttachments`: group parked request context and
/// session context separately (runtime-announced env/model/date/desktop are
/// excluded).
pub fn build_meta_user_attachments(sections: &[ContextSection]) -> Vec<ContextMetaUserAttachment> {
    let sources = [
        ContextMetaUserAttachmentSource::ContextPrefix,
        ContextMetaUserAttachmentSource::SessionContext,
    ];
    let mut attachments = Vec::new();
    for attachment_source in sources {
        let grouped: Vec<&ContextSection> = sections
            .iter()
            .filter(|section| {
                section.injection_target == ContextInjectionTarget::MetaUser
                    && !RUNTIME_ANNOUNCED_SOURCES.contains(&section.source)
                    && attachment_source_mapping(section.source) == attachment_source
            })
            .collect();
        let content = build_section_content(&grouped);
        if content.is_empty() {
            continue;
        }
        let files: Vec<InstructionFile> = grouped
            .iter()
            .flat_map(|section| section.instruction_files.clone().unwrap_or_default())
            .collect();
        attachments.push(ContextMetaUserAttachment {
            source: attachment_source,
            content,
            files: (!files.is_empty()).then_some(files),
        });
    }
    attachments
}

/// Recompute token estimate helper for callers constructing custom sections.
pub fn estimate_section_tokens(content: &str) -> usize {
    estimate_tokens(content)
}
