//! AskUserQuestion: structured multiple-choice clarification questions.
//! Answers arrive either as input (injected by the permission/interaction
//! component) or through an injected `AskUserQuestionPort`; without either the
//! handler fails honestly instead of inventing user preferences.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::error::{CoreError, CoreErrorType, ToolError, ToolHandlerFailure};
use crate::tool::context::ToolContext;
use crate::tool::spec::{ToolHandler, ToolSpec};
use crate::types::{RiskLevel, SideEffectScope, ToolMetadata, ToolPermissionPatternSource};

use super::support::{handler_failure, with_timeout, PermBuilder};

pub const ASK_USER_QUESTION_TOOL_NAME: &str = "AskUserQuestion";

fn regex(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).expect("valid ask-user-question preview regex")
}

fn validate_preview(preview: &str) -> Result<(), String> {
    let marker = regex(r"(?i)<!doctype\b|<!--|</?\s*[a-z][a-z0-9:-]*(?:\s[^<>]*)?>");
    if !marker.is_match(preview) {
        return Ok(());
    }
    if regex(r"(?i)<!doctype\b|</?\s*(?:html|body)\b").is_match(preview) {
        return Err("HTML preview must be a fragment without html, body, or doctype".to_string());
    }
    if regex(r"(?i)</?\s*(?:script|style)\b").is_match(preview) {
        return Err("HTML preview cannot contain script or style tags".to_string());
    }
    if !regex(r"(?i)</?\s*[a-z][a-z0-9:-]*(?:\s[^<>]*)?>").is_match(preview) {
        return Err("HTML preview must contain an HTML tag".to_string());
    }
    Ok(())
}

fn validate_question_object(question: &Value, index: usize) -> Result<(), String> {
    let Some(object) = question.as_object() else {
        return Err(format!("questions[{index}] must be an object"));
    };
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "question" | "header" | "options" | "multiSelect"
        ) {
            return Err(format!(
                "Unknown question field in questions[{index}]: {key}"
            ));
        }
    }
    match object.get("question") {
        Some(Value::String(_)) => {}
        _ => return Err(format!("questions[{index}].question must be a string")),
    }
    match object.get("header") {
        Some(Value::String(_)) => {}
        _ => return Err(format!("questions[{index}].header must be a string")),
    }
    if let Some(value) = object.get("multiSelect") {
        if !value.is_boolean() {
            return Err(format!("questions[{index}].multiSelect must be a boolean"));
        }
    }
    let Some(options) = object.get("options").and_then(Value::as_array) else {
        return Err(format!("questions[{index}].options must be an array"));
    };
    if options.len() < 2 || options.len() > 4 {
        return Err(format!(
            "questions[{index}].options must contain between 2 and 4 options"
        ));
    }
    let mut labels: Vec<String> = Vec::new();
    for (option_index, option) in options.iter().enumerate() {
        let Some(option_object) = option.as_object() else {
            return Err(format!(
                "questions[{index}].options[{option_index}] must be an object"
            ));
        };
        for key in option_object.keys() {
            if !matches!(key.as_str(), "label" | "description" | "preview") {
                return Err(format!(
                    "Unknown option field in questions[{index}].options[{option_index}]: {key}"
                ));
            }
        }
        let Some(label) = option_object.get("label").and_then(Value::as_str) else {
            return Err(format!(
                "questions[{index}].options[{option_index}].label must be a string"
            ));
        };
        if label.trim().is_empty() {
            return Err(format!(
                "questions[{index}].options[{option_index}].label must not be empty"
            ));
        }
        if !option_object
            .get("description")
            .map(Value::is_string)
            .unwrap_or(false)
        {
            return Err(format!(
                "questions[{index}].options[{option_index}].description must be a string"
            ));
        }
        if let Some(preview) = option_object.get("preview") {
            let Some(preview) = preview.as_str() else {
                return Err(format!(
                    "questions[{index}].options[{option_index}].preview must be a string"
                ));
            };
            validate_preview(preview).map_err(|message| {
                format!("questions[{index}].options[{option_index}]: {message}")
            })?;
        }
        labels.push(label.to_string());
    }
    let unique: std::collections::HashSet<&String> = labels.iter().collect();
    if unique.len() != labels.len() {
        return Err(format!(
            "questions[{index}].options: Option labels must be unique within each question"
        ));
    }
    if labels
        .iter()
        .any(|label| label.trim().eq_ignore_ascii_case("other"))
    {
        return Err(format!(
            "questions[{index}].options: Do not include an Other option; clients provide it automatically"
        ));
    }
    Ok(())
}

fn parse_annotations(value: &Value) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err("`annotations` must be an object".to_string());
    };
    for annotation in object.values() {
        let Some(annotation_object) = annotation.as_object() else {
            return Err("Each annotation must be an object".to_string());
        };
        for key in annotation_object.keys() {
            if !matches!(key.as_str(), "preview" | "notes") {
                return Err(format!("Unknown annotation field: {key}"));
            }
        }
        for key in ["preview", "notes"] {
            if let Some(value) = annotation_object.get(key) {
                if !value.is_string() {
                    return Err(format!("annotation `{key}` must be a string"));
                }
            }
        }
    }
    Ok(())
}

fn validate_ask_input(input: &Value) -> Result<Vec<Value>, String> {
    let Some(object) = input.as_object() else {
        return Err("AskUserQuestion input must be an object".to_string());
    };
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "questions" | "answers" | "annotations" | "metadata"
        ) {
            return Err(format!("Unknown AskUserQuestion input field: {key}"));
        }
    }
    let Some(questions) = object.get("questions").and_then(Value::as_array) else {
        return Err("`questions` must be an array".to_string());
    };
    if questions.is_empty() || questions.len() > 4 {
        return Err("questions must contain between 1 and 4 questions".to_string());
    }
    let mut question_texts = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        validate_question_object(question, index)?;
        question_texts.push(
            question
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
    }
    let unique: std::collections::HashSet<&String> = question_texts.iter().collect();
    if unique.len() != question_texts.len() {
        return Err("Question texts must be unique".to_string());
    }
    if let Some(answers) = object.get("answers") {
        let Some(answer_object) = answers.as_object() else {
            return Err("`answers` must be an object".to_string());
        };
        for (question, answer) in answer_object {
            let Some(answer_text) = answer.as_str() else {
                return Err(format!("Answer for question `{question}` must be a string"));
            };
            if answer_text.trim().is_empty() {
                return Err(format!(
                    "Blank answer is not allowed for question: {question}"
                ));
            }
        }
    }
    if let Some(annotations) = object.get("annotations") {
        parse_annotations(annotations)?;
    }
    if let Some(metadata) = object.get("metadata") {
        let Some(metadata_object) = metadata.as_object() else {
            return Err("`metadata` must be an object".to_string());
        };
        for key in metadata_object.keys() {
            if key != "source" {
                return Err(format!("Unknown metadata field: {key}"));
            }
        }
        if let Some(source) = metadata_object.get("source") {
            if !source.is_string() {
                return Err("metadata.source must be a string".to_string());
            }
        }
    }
    Ok(questions.clone())
}

fn validate_ask_user_question(input: &Value) -> Result<(), ToolHandlerFailure> {
    validate_ask_input(input)
        .map(|_| ())
        .map_err(|message| ToolHandlerFailure::new(1, message))
}

fn format_model_content(output: &Value) -> String {
    let answers = output
        .get("answers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if answers.is_empty() {
        return "The user did not provide answers to these questions. Continue using your best judgment; do not treat this as a rejection or invent a user preference.".to_string();
    }
    let annotations = output.get("annotations").and_then(Value::as_object);
    let answers_text = answers
        .iter()
        .map(|(question, answer)| {
            let mut parts = vec![format!(
                "\"{question}\"=\"{}\"",
                answer.as_str().unwrap_or_default()
            )];
            if let Some(annotation) = annotations.and_then(|map| map.get(question)) {
                if let Some(preview) = annotation.get("preview").and_then(Value::as_str) {
                    parts.push(format!("selected preview:\n{preview}"));
                }
                if let Some(notes) = annotation.get("notes").and_then(Value::as_str) {
                    parts.push(format!("user notes: {notes}"));
                }
            }
            parts.join(" ")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let questions = output
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let unanswered = questions
        .iter()
        .filter(|question| {
            question
                .get("question")
                .and_then(Value::as_str)
                .map(|text| !answers.contains_key(text))
                .unwrap_or(false)
        })
        .count();
    if unanswered > 0 {
        format!(
            "The user answered some questions and skipped {unanswered}. Provided answers: {answers_text}. Continue with the provided answers and use your best judgment for the unanswered questions; do not invent user preferences."
        )
    } else {
        format!("User has answered your questions: {answers_text}. You can now continue with the user's answers in mind.")
    }
}

pub struct AskUserQuestionHandler;

#[async_trait]
impl ToolHandler for AskUserQuestionHandler {
    async fn handle(&self, input: Value, context: &ToolContext) -> Result<Value, ToolError> {
        let questions =
            validate_ask_input(&input).map_err(|message| handler_failure(1, message))?;
        let questions_value = Value::Array(questions);
        let object = input.as_object().expect("validated object");
        if let Some(answers) = object.get("answers") {
            let mut output = serde_json::Map::new();
            output.insert("questions".into(), questions_value);
            output.insert("answers".into(), answers.clone());
            if let Some(annotations) = object.get("annotations") {
                output.insert("annotations".into(), annotations.clone());
            }
            return Ok(Value::Object(output));
        }
        if let Some(port) = context.ports.ask_user_question.clone() {
            let collected = port.ask(&questions_value, context).await?;
            let mut output = serde_json::Map::new();
            if let Some(collected_object) = collected.as_object() {
                let (answers, annotations) = if let Some(answers) = collected_object.get("answers")
                {
                    (
                        answers.clone(),
                        collected_object.get("annotations").cloned(),
                    )
                } else {
                    (collected.clone(), None)
                };
                output.insert("questions".into(), questions_value);
                output.insert("answers".into(), answers);
                if let Some(annotations) = annotations {
                    output.insert("annotations".into(), annotations);
                }
                return Ok(Value::Object(output));
            }
            return Err(handler_failure(
                1,
                "AskUserQuestionPort returned an invalid answers payload",
            ));
        }
        Err(ToolError::Core(
            CoreError::new(
                CoreErrorType::ToolExecutionFailed,
                "AskUserQuestion requires user answers before execution",
            )
            .recoverable(true)
            .context(json!({
                "issues": [{
                    "message": "Answers have not been collected yet",
                    "path": ["answers"]
                }],
                "toolCallId": context.tool_call_id,
                "toolName": ASK_USER_QUESTION_TOOL_NAME
            })),
        ))
    }
}

pub fn create_ask_user_question_tool_spec() -> ToolSpec {
    let metadata = ToolMetadata::new(
        ASK_USER_QUESTION_TOOL_NAME,
        true,
        false,
        true,
        SideEffectScope::UserInteraction,
        RiskLevel::Low,
        true,
    )
    .description("Use this tool only when you are blocked on a decision that is genuinely the user's to make: one you cannot resolve from the request, the code, or sensible defaults.\n\nUsage notes:\n- Users will always be able to select \"Other\" to provide custom text input\n- Use multiSelect: true to allow multiple answers to be selected for a question\n- If you recommend a specific option, make that the first option in the list and add \"(Recommended)\" at the end of the label\n\nPlan mode note: To switch into plan mode, use EnterPlanMode (not this tool). Once in plan mode, use this tool to clarify requirements or choose between approaches BEFORE finalizing your plan. Do NOT use this tool to ask \"Is my plan ready?\", \"Should I proceed?\", or otherwise reference \"the plan\" in questions — the user cannot see the plan until you call ExitPlanMode for approval.\n\nReserve this for decisions where the user's answer changes what you do next — not for choices with a conventional default or facts you can verify in the codebase yourself. In those cases pick the obvious option, mention it in your response, and proceed.\n\nPreview feature:\nUse the optional `preview` field on options when presenting concrete artifacts that users need to visually compare:\n- ASCII mockups of UI layouts or components\n- Code snippets showing different implementations\n- Diagram variations\n- Configuration examples\n\nPreview content is rendered as markdown in a monospace box. Multi-line text with newlines is supported. When any option has a preview, the UI switches to a side-by-side layout with a vertical option list on the left and preview on the right. Do not use previews for simple preference questions where labels and descriptions suffice. Note: previews are only supported for single-select questions (not multiSelect).\n")
    .requires_user_interaction(true)
    .timeout_ms(30_000)
    .max_output_bytes(100_000);
    let permission = PermBuilder::new(
        "userInteraction.askQuestion",
        "AskUserQuestion pauses execution to collect answers from the user",
    )
    .risk(RiskLevel::Low)
    .scope(SideEffectScope::UserInteraction)
    .needs_approval(true)
    .patterns(&[
        ToolPermissionPatternSource::ToolName,
        ToolPermissionPatternSource::Input,
    ])
    .allow_patterns(&[ToolPermissionPatternSource::ToolName])
    .build();
    let option_schema = json!({
        "type": "object",
        "properties": {
            "label": {"type": "string"},
            "description": {"type": "string"},
            "preview": {"type": "string"}
        },
        "required": ["label", "description"],
        "additionalProperties": false
    });
    let question_schema = json!({
        "type": "object",
        "properties": {
            "question": {"type": "string"},
            "header": {"type": "string"},
            "options": {"type": "array", "minItems": 2, "maxItems": 4, "items": option_schema},
            "multiSelect": {"type": "boolean"}
        },
        "required": ["question", "header", "options"],
        "additionalProperties": false
    });
    let annotation_schema = json!({
        "type": "object",
        "properties": {
            "preview": {"type": "string"},
            "notes": {"type": "string"}
        },
        "additionalProperties": false
    });
    let schema = json!({
        "type": "object",
        "properties": {
            "questions": {
                "type": "array",
                "minItems": 1,
                "maxItems": 4,
                "items": question_schema
            },
            "answers": {
                "type": "object",
                "additionalProperties": {"type": "string"}
            },
            "annotations": {
                "type": "object",
                "additionalProperties": annotation_schema
            },
            "metadata": {
                "type": "object",
                "properties": {"source": {"type": "string"}},
                "additionalProperties": false
            }
        },
        "required": ["questions"],
        "additionalProperties": false
    });
    let mut spec = with_timeout(
        ToolSpec::new(
            metadata,
            "Ask the user multiple-choice clarification questions and continue with their answers",
            permission,
            Arc::new(AskUserQuestionHandler),
            schema,
        ),
        30_000,
        Some(30_000),
    );
    spec.validate_input = Some(Arc::new(|input, _ctx| validate_ask_user_question(input)));
    spec.format_model_content = Some(Arc::new(format_model_content));
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ports::{AskUserQuestionPort, ToolPorts};

    struct StaticAskPort;

    #[async_trait]
    impl AskUserQuestionPort for StaticAskPort {
        async fn ask(
            &self,
            _questions: &Value,
            _context: &ToolContext,
        ) -> Result<Value, CoreError> {
            Ok(json!({"Which library?": "Rust"}))
        }
    }

    #[tokio::test]
    async fn ask_user_question_returns_injected_answers() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), dir.path(), "session-ask");
        let base = json!({
            "questions": [{
                "question": "Which library?",
                "header": "Library",
                "options": [
                    {"label": "Rust", "description": "Use Rust"},
                    {"label": "Go", "description": "Use Go"}
                ]
            }]
        });
        let missing = AskUserQuestionHandler
            .handle(base.clone(), &ctx)
            .await
            .unwrap_err();
        match missing {
            ToolError::Core(core) => {
                assert_eq!(core.error_type, CoreErrorType::ToolExecutionFailed);
                assert!(core.message.contains("requires user answers"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let ctx_with_port = ctx
            .clone_for_call("call_ask", crate::tool::cancel::CancelToken::new())
            .with_ports(ToolPorts {
                ask_user_question: Some(Arc::new(StaticAskPort)),
                ..Default::default()
            });
        let output = AskUserQuestionHandler
            .handle(base, &ctx_with_port)
            .await
            .unwrap();
        assert_eq!(output["answers"]["Which library?"], "Rust");
        assert!(format_model_content(&output).contains("User has answered your questions"));

        let mut answered = output.clone();
        answered["annotations"] = json!({"Which library?": {"notes": "prefer rust"}});
        assert_eq!(
            AskUserQuestionHandler.handle(answered, &ctx).await.unwrap()["answers"]
                ["Which library?"],
            "Rust"
        );
    }

    #[test]
    fn ask_user_question_validates_contract_rules() {
        let valid = json!({
            "questions": [{
                "question": "Pick one?",
                "header": "Pick",
                "options": [
                    {"label": "A", "description": "a"},
                    {"label": "B", "description": "b", "preview": "<pre>code</pre>"}
                ],
                "multiSelect": false
            }]
        });
        assert!(validate_ask_input(&valid).is_ok());

        let duplicate_label = json!({
            "questions": [{
                "question": "Pick one?",
                "header": "Pick",
                "options": [
                    {"label": "A", "description": "a"},
                    {"label": "A", "description": "b"}
                ]
            }]
        });
        assert!(validate_ask_input(&duplicate_label)
            .unwrap_err()
            .contains("unique"));

        let other = json!({
            "questions": [{
                "question": "Pick one?",
                "header": "Pick",
                "options": [
                    {"label": "Other", "description": "a"},
                    {"label": "B", "description": "b"}
                ]
            }]
        });
        assert!(validate_ask_input(&other).unwrap_err().contains("Other"));

        let bad_preview = json!({
            "questions": [{
                "question": "Pick one?",
                "header": "Pick",
                "options": [
                    {"label": "A", "description": "a", "preview": "<script>alert(1)</script>"},
                    {"label": "B", "description": "b"}
                ]
            }]
        });
        assert!(validate_ask_input(&bad_preview)
            .unwrap_err()
            .contains("script or style"));

        let blank_answer = json!({
            "questions": valid["questions"],
            "answers": {"Pick one?": "  "}
        });
        assert!(validate_ask_input(&blank_answer)
            .unwrap_err()
            .contains("Blank answer"));
    }
}
