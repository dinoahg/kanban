//! Wire types for Pi's `--mode rpc` JSONL protocol.
//!
//! Pi writes one JSON object per line on stdout (events, command responses and
//! extension UI requests) and reads one JSON object per line on stdin
//! (commands and extension UI responses). See Pi's `docs/rpc.md`,
//! `docs/rpc-commands.md`, `docs/json.md` and `docs/rpc-extension-ui.md`.
//!
//! The kanban executor also writes a few synthetic `kanban_*` records into the
//! same log stream (see [`KanbanLogEvent`]) so that normalization stays a pure
//! function of the logged lines.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use workspace_utils::approvals::QuestionStatus;

use crate::{
    executors::{ExecutorError, codex::client::LogWriter},
    logs::AskUserQuestionItem,
};

/// Tool name under which extension dialogs appear as questions in the chat.
pub const QUESTION_TOOL_NAME: &str = "AskUserQuestion";

/// One record read from Pi's stdout.
///
/// ```ignore
/// let line = r#"{"type":"agent_settled","aborted":false}"#;
/// let output: PiOutput = serde_json::from_str(line)?;
/// assert!(matches!(output, PiOutput::AgentSettled { aborted: false }));
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PiOutput {
    Response(RpcResponse),
    AgentStart,
    /// Carries every message of the run; intentionally not parsed.
    AgentEnd,
    AgentSettled {
        #[serde(default)]
        aborted: bool,
    },
    TurnStart,
    /// Duplicates the matching `message_end`; intentionally not parsed.
    TurnEnd,
    MessageStart {
        message: PiMessage,
    },
    #[serde(rename_all = "camelCase")]
    MessageUpdate {
        assistant_message_event: AssistantMessageEvent,
    },
    MessageEnd {
        message: PiMessage,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        #[serde(default)]
        args: Value,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionUpdate {
        tool_call_id: String,
        #[serde(default)]
        partial_result: Value,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionEnd {
        tool_call_id: String,
        #[serde(default)]
        result: Value,
        #[serde(default)]
        is_error: bool,
    },
    CompactionStart {
        reason: CompactionReason,
    },
    #[serde(rename_all = "camelCase")]
    CompactionEnd {
        reason: CompactionReason,
        #[serde(default)]
        result: Option<CompactionResult>,
        #[serde(default)]
        aborted: bool,
        #[serde(default)]
        error_message: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    #[serde(rename_all = "camelCase")]
    AutoRetryEnd {
        success: bool,
        #[serde(default)]
        final_error: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ExtensionError {
        extension_path: String,
        event: String,
        error: String,
    },
    ExtensionUiRequest(ExtensionUiRequest),
    /// Any event the executor does not use (`queue_update`, `entry_appended`, ...).
    #[serde(other)]
    Ignored,
}

impl PiOutput {
    /// Whether the normalizer needs this record, i.e. whether it is worth persisting in the logs.
    pub fn is_worth_logging(&self) -> bool {
        match self {
            Self::AgentEnd | Self::TurnEnd | Self::Ignored | Self::TurnStart => false,
            // Only `get_state` carries what normalization needs (session id, context window).
            Self::Response(response) => response.command == "get_state",
            Self::MessageStart { message } | Self::MessageEnd { message } => {
                !matches!(message, PiMessage::Other)
            }
            Self::ExtensionUiRequest(request) => {
                matches!(request.method, ExtensionUiMethod::Notify { .. })
            }
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
}

/// Response to a command sent on stdin.
#[derive(Debug, Clone, Deserialize)]
pub struct RpcResponse {
    #[serde(default)]
    pub id: Option<String>,
    pub command: String,
    pub success: bool,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

impl RpcResponse {
    /// Decode `data` into `T`, turning a failed response into an error.
    pub fn into_data<T: serde::de::DeserializeOwned>(self) -> Result<T, ExecutorError> {
        if !self.success {
            return Err(self.into_error());
        }
        serde_json::from_value(self.data.unwrap_or(Value::Null)).map_err(ExecutorError::Json)
    }

    /// Error describing a failed response (or a generic one for successful responses).
    pub fn into_error(self) -> ExecutorError {
        let reason = self
            .error
            .unwrap_or_else(|| "Pi reported a failure without a message".to_string());
        ExecutorError::Io(std::io::Error::other(format!(
            "Pi command `{}` failed: {reason}",
            self.command
        )))
    }
}

/// Disposition returned by the `prompt` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PromptDisposition {
    /// An extension command or input handler consumed the prompt; no agent run was started by it.
    Handled,
    /// The prompt was queued behind an active run.
    Queued,
    /// The prompt started an agent run.
    Started,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PromptResult {
    pub disposition: PromptDisposition,
}

/// `data` of the `get_state` response.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiSessionState {
    #[serde(default)]
    pub session_id: Option<String>,
    /// Whether an agent run is in progress right now.
    #[serde(default)]
    pub is_streaming: bool,
    #[serde(default)]
    pub model: Option<PiActiveModel>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiActiveModel {
    #[serde(default)]
    pub context_window: Option<u64>,
}

/// `data` of the `get_commands` response.
#[derive(Debug, Clone, Deserialize)]
pub struct PiCommandList {
    pub commands: Vec<PiCommandInfo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PiCommandInfo {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// `data` of the `compact` response and `result` of `compaction_end`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionResult {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub tokens_before: Option<u64>,
    #[serde(default)]
    pub estimated_tokens_after: Option<u64>,
}

/// `data` of the `get_session_stats` response.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStats {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub session_file: Option<String>,
    #[serde(default)]
    pub user_messages: u64,
    #[serde(default)]
    pub assistant_messages: u64,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub tokens: SessionTokens,
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub context_usage: Option<ContextUsage>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTokens {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
    #[serde(default)]
    pub total: u64,
}

/// Current context window usage; `tokens` and `percent` are `null` right after compaction.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    #[serde(default)]
    pub tokens: Option<u64>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub percent: Option<f64>,
}

/// `data` of the `export_html` response.
#[derive(Debug, Clone, Deserialize)]
pub struct ExportResult {
    pub path: String,
}

/// A message inside `message_start` / `message_end`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum PiMessage {
    User(UserMessage),
    Assistant(AssistantMessage),
    /// System, tool result, bash execution, custom and summary messages.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserMessage {
    pub content: UserContent,
}

/// User content is either a plain string or a list of content blocks.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl UserContent {
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub usage: Option<PiUsage>,
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    #[serde(default)]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    Pending,
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
    Deferred,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
    },
    /// Tool calls are rendered from `tool_execution_*` events instead.
    ToolCall,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiUsage {
    #[serde(default)]
    pub total_tokens: u64,
}

/// The delta-only update carried by `message_update`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantMessageEvent {
    #[serde(rename_all = "camelCase")]
    TextDelta { content_index: usize, delta: String },
    #[serde(rename_all = "camelCase")]
    TextEnd {
        content_index: usize,
        content: String,
    },
    #[serde(rename_all = "camelCase")]
    ThinkingDelta { content_index: usize, delta: String },
    #[serde(rename_all = "camelCase")]
    ThinkingEnd {
        content_index: usize,
        content: String,
    },
    #[serde(other)]
    Other,
}

/// `extension_ui_request` record. Dialog methods expect an [`PiCommand::ExtensionUiResponse`].
#[derive(Debug, Clone, Deserialize)]
pub struct ExtensionUiRequest {
    pub id: String,
    #[serde(flatten)]
    pub method: ExtensionUiMethod,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "method")]
pub enum ExtensionUiMethod {
    #[serde(rename = "select")]
    Select {
        title: String,
        options: Vec<String>,
        #[serde(default)]
        timeout: Option<u64>,
    },
    #[serde(rename = "confirm")]
    Confirm {
        title: String,
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        timeout: Option<u64>,
    },
    #[serde(rename = "input")]
    Input {
        title: String,
        #[serde(default)]
        timeout: Option<u64>,
    },
    #[serde(rename = "editor")]
    Editor {
        title: String,
        #[serde(default)]
        prefill: Option<String>,
        #[serde(default)]
        timeout: Option<u64>,
    },
    #[serde(rename = "notify")]
    Notify {
        message: String,
        #[serde(default, rename = "notifyType")]
        notify_type: Option<NotifyType>,
    },
    /// Methods that never wait for an answer and have no kanban counterpart.
    #[serde(
        rename = "setStatus",
        alias = "setWidget",
        alias = "setTitle",
        alias = "set_editor_text"
    )]
    FireAndForget,
    /// A method this executor does not know; Pi may be waiting for an answer, so it is cancelled.
    #[serde(other)]
    Unsupported,
}

/// Methods of `extension_ui_request` that Pi never waits on.
const FIRE_AND_FORGET_METHODS: [&str; 5] = [
    "notify",
    "setStatus",
    "setWidget",
    "setTitle",
    "set_editor_text",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyType {
    Info,
    Warning,
    Error,
}

/// A command written to Pi's stdin.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PiCommand {
    GetState,
    GetCommands,
    GetSessionStats,
    Abort,
    Prompt {
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    Compact {
        #[serde(skip_serializing_if = "Option::is_none")]
        custom_instructions: Option<String>,
    },
    SetSessionName {
        name: String,
    },
    #[serde(rename_all = "camelCase")]
    ExportHtml {
        #[serde(skip_serializing_if = "Option::is_none")]
        output_path: Option<String>,
    },
    ExtensionUiResponse(ExtensionUiResponse),
}

/// Answer to an extension UI dialog; exactly one of the fields is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtensionUiResponse {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
}

impl ExtensionUiResponse {
    /// Cancellation for a dialog request that could not be parsed, so Pi does not wait forever.
    ///
    /// `None` when the line is not an `extension_ui_request` with an `id`, or needs no answer.
    ///
    /// ```ignore
    /// let line = r#"{"type":"extension_ui_request","id":"7","method":"select"}"#;
    /// assert_eq!(ExtensionUiResponse::for_unparseable_request(line), Some(ExtensionUiResponse::cancelled("7")));
    /// ```
    pub fn for_unparseable_request(raw_line: &str) -> Option<Self> {
        let record: Value = serde_json::from_str(raw_line).ok()?;
        if record.get("type")?.as_str()? != "extension_ui_request" {
            return None;
        }
        let method = record.get("method").and_then(Value::as_str);
        if method.is_some_and(|method| FIRE_AND_FORGET_METHODS.contains(&method)) {
            return None;
        }
        Some(Self::cancelled(record.get("id")?.as_str()?))
    }

    pub fn value(id: &str, value: impl Into<String>) -> Self {
        Self {
            id: id.to_string(),
            value: Some(value.into()),
            confirmed: None,
            cancelled: None,
        }
    }

    pub fn confirmed(id: &str, confirmed: bool) -> Self {
        Self {
            id: id.to_string(),
            value: None,
            confirmed: Some(confirmed),
            cancelled: None,
        }
    }

    pub fn cancelled(id: &str) -> Self {
        Self {
            id: id.to_string(),
            value: None,
            confirmed: None,
            cancelled: Some(true),
        }
    }
}

/// Envelope adding the optional correlation `id` to a command.
#[derive(Serialize)]
pub struct RpcRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub command: &'a PiCommand,
}

/// Synthetic records the executor writes into the log stream next to Pi's own output.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KanbanLogEvent {
    /// Result of a kanban-handled slash command such as `/compact`.
    KanbanCommandResult {
        command: String,
        success: bool,
        markdown: String,
    },
    /// An extension dialog was turned into a question waiting for the user.
    KanbanQuestionRequested {
        request_id: String,
        approval_id: String,
        questions: Vec<AskUserQuestionItem>,
    },
    /// The question for an extension dialog was answered or timed out.
    KanbanQuestionResolved {
        request_id: String,
        status: QuestionStatus,
    },
    /// The question for an extension dialog was withdrawn because the run was stopped.
    KanbanQuestionCancelled { request_id: String },
    /// Something the user should know that is neither an error nor Pi output.
    KanbanNotice { message: String },
    /// The executor itself failed (not Pi).
    KanbanError { message: String },
}

/// Any line of the log stream: either a synthetic kanban record or a Pi record.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum PiLogLine {
    Kanban(KanbanLogEvent),
    Pi(PiOutput),
}

impl KanbanLogEvent {
    pub fn to_log_line(&self) -> Result<String, ExecutorError> {
        serde_json::to_string(self).map_err(ExecutorError::Json)
    }

    /// Append this event to the log stream; failures are only traced because logging must not fail a run.
    ///
    /// ```ignore
    /// KanbanLogEvent::KanbanError { message: "boom".into() }.write(&log_writer).await;
    /// ```
    pub async fn write(&self, log_writer: &LogWriter) {
        match self.to_log_line() {
            Ok(line) => {
                if let Err(error) = log_writer.log_raw(&line).await {
                    tracing::warn!("Failed to write Pi log event: {error}");
                }
            }
            Err(error) => tracing::warn!("Failed to serialize Pi log event: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(line: &str) -> PiOutput {
        serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}"))
    }

    // Records below are verbatim (trimmed) output of pi 1.7.0 in `--mode rpc`.
    #[test]
    fn prompt_response_reports_its_disposition() {
        let PiOutput::Response(response) = parse(
            r#"{"type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}"#,
        ) else {
            panic!("expected response");
        };
        let result: PromptResult = response.into_data().unwrap();
        assert_eq!(result.disposition, PromptDisposition::Started);

        let PiOutput::Response(handled) = parse(
            r#"{"id":"1","type":"response","command":"prompt","success":true,"data":{"disposition":"handled"}}"#,
        ) else {
            panic!("expected response");
        };
        assert_eq!(handled.id.as_deref(), Some("1"));
        assert_eq!(
            handled.into_data::<PromptResult>().unwrap().disposition,
            PromptDisposition::Handled
        );
    }

    #[test]
    fn failed_response_becomes_an_error_with_pi_reason() {
        let PiOutput::Response(response) = parse(
            r#"{"type":"response","command":"compact","success":false,"error":"Nothing to compact (session too small)"}"#,
        ) else {
            panic!("expected response");
        };
        let error = response.into_data::<CompactionResult>().unwrap_err();
        assert!(error.to_string().contains("Nothing to compact"), "{error}");
    }

    #[test]
    fn get_state_response_carries_session_id_and_context_window() {
        let PiOutput::Response(response) = parse(
            r#"{"id":"s","type":"response","command":"get_state","success":true,"data":{"model":{"id":"us.anthropic.claude-sonnet-4-5-20250929-v1:0","provider":"amazon-bedrock","contextWindow":200000,"maxTokens":64000},"thinkingLevel":"low","isStreaming":false,"sessionId":"01a272b8-f17d-701c-b37e-aa38f99682ce","messageCount":0}}"#,
        ) else {
            panic!("expected response");
        };
        let state: PiSessionState = response.into_data().unwrap();
        assert_eq!(
            state.session_id.as_deref(),
            Some("01a272b8-f17d-701c-b37e-aa38f99682ce")
        );
        assert_eq!(state.model.unwrap().context_window, Some(200000));
    }

    #[test]
    fn only_records_needed_for_normalization_are_logged() {
        let logged = |line: &str| parse(line).is_worth_logging();
        assert!(logged(
            r#"{"type":"response","command":"get_state","success":true,"data":{}}"#
        ));
        assert!(!logged(
            r#"{"type":"response","command":"get_commands","success":true,"data":{"commands":[]}}"#
        ));
        assert!(!logged(
            r#"{"type":"agent_end","messages":[{"role":"user","content":"x"}],"willRetry":false}"#
        ));
        assert!(!logged(r#"{"type":"turn_start"}"#));
        assert!(!logged(
            r#"{"type":"entry_appended","entry":{"type":"custom"}}"#
        ));
        assert!(!logged(
            r#"{"type":"message_start","message":{"role":"system","content":"","sections":{}}}"#
        ));
        assert!(!logged(
            r#"{"type":"message_end","message":{"role":"toolResult","toolCallId":"t","content":[],"isError":false}}"#
        ));
        assert!(logged(
            r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"stop"}}"#
        ));
        assert!(logged(r#"{"type":"agent_settled","aborted":false}"#));
        assert!(logged(
            r#"{"type":"tool_execution_start","toolCallId":"t","toolName":"bash","args":{"command":"ls"}}"#
        ));
        assert!(logged(
            r#"{"type":"extension_ui_request","id":"1","method":"notify","message":"hi","notifyType":"info"}"#
        ));
        assert!(!logged(
            r#"{"type":"extension_ui_request","id":"2","method":"setStatus","statusKey":"k"}"#
        ));
        assert!(!logged(
            r#"{"type":"extension_ui_request","id":"3","method":"select","title":"t","options":["a"]}"#
        ));
    }

    #[test]
    fn assistant_message_end_exposes_stop_reason_usage_and_blocks() {
        let PiOutput::MessageEnd {
            message: PiMessage::Assistant(message),
        } = parse(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"toolCall","id":"t1","name":"bash","arguments":{"command":"ls"}},{"type":"text","text":"Done."}],"usage":{"input":14,"output":30,"cacheRead":9565,"cacheWrite":263,"totalTokens":9872},"stopReason":"error","errorMessage":"boom"}}"#,
        )
        else {
            panic!("expected assistant message end");
        };
        assert_eq!(message.stop_reason, Some(StopReason::Error));
        assert_eq!(message.error_message.as_deref(), Some("boom"));
        assert_eq!(message.usage.unwrap().total_tokens, 9872);
        assert!(matches!(
            &message.content[..],
            [
                ContentBlock::Thinking { .. },
                ContentBlock::ToolCall,
                ContentBlock::Text { .. }
            ]
        ));
    }

    #[test]
    fn user_message_content_may_be_text_or_blocks() {
        for (record, expected) in [
            (
                r#"{"type":"message_end","message":{"role":"user","content":"plain"}}"#,
                "plain",
            ),
            (
                r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"a"},{"type":"image","data":"x","mimeType":"image/png"},{"type":"text","text":"b"}]}}"#,
                "a\nb",
            ),
        ] {
            let PiOutput::MessageEnd {
                message: PiMessage::User(message),
            } = parse(record)
            else {
                panic!("expected user message end");
            };
            assert_eq!(message.content.text(), expected);
        }
    }

    #[test]
    fn commands_serialize_to_pi_wire_format() {
        let wire = |command: PiCommand, id: Option<&str>| {
            serde_json::to_value(RpcRequest {
                id: id.map(str::to_string),
                command: &command,
            })
            .unwrap()
        };
        assert_eq!(
            wire(PiCommand::GetState, Some("1")),
            json!({"id": "1", "type": "get_state"})
        );
        assert_eq!(
            wire(
                PiCommand::Prompt {
                    message: "hi".into()
                },
                Some("2")
            ),
            json!({"id": "2", "type": "prompt", "message": "hi"})
        );
        assert_eq!(
            wire(
                PiCommand::Compact {
                    custom_instructions: Some("short".into())
                },
                None
            ),
            json!({"type": "compact", "customInstructions": "short"})
        );
        assert_eq!(
            wire(
                PiCommand::Compact {
                    custom_instructions: None
                },
                None
            ),
            json!({"type": "compact"})
        );
        assert_eq!(
            wire(
                PiCommand::ExportHtml {
                    output_path: Some("/tmp/s.html".into())
                },
                None
            ),
            json!({"type": "export_html", "outputPath": "/tmp/s.html"})
        );
        assert_eq!(
            wire(PiCommand::SetSessionName { name: "n".into() }, None),
            json!({"type": "set_session_name", "name": "n"})
        );
        assert_eq!(wire(PiCommand::Abort, None), json!({"type": "abort"}));
    }
}
