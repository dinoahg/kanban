//! Turns Pi's RPC output (as written to the log stream) into normalized conversation entries.
//!
//! The processor is a pure function of the logged lines, which are Pi's own
//! JSON records plus a few synthetic `kanban_*` records (see
//! [`KanbanLogEvent`]). Streaming text and thinking are rendered from the
//! `text_delta` / `thinking_delta` updates and replaced by the authoritative
//! content of `message_end`.

use std::{collections::HashMap, path::Path, sync::Arc};

use futures::StreamExt;
use json_patch::Patch;
use workspace_utils::{
    approvals::{QuestionAnswer, QuestionStatus},
    msg_store::MsgStore,
};

use super::{
    protocol::{
        AssistantMessage, AssistantMessageEvent, CompactionReason, CompactionResult, ContentBlock,
        ExtensionUiMethod, KanbanLogEvent, NotifyType, PiLogLine, PiMessage, PiOutput,
        PiSessionState, QUESTION_TOOL_NAME, RpcResponse, StopReason,
    },
    slash_commands::format_compaction,
    tool_actions::{action_for_tool, apply_final_result, apply_partial_result, entry_content},
};
use crate::logs::{
    ActionType, AnsweredQuestion, AskUserQuestionItem, NormalizedEntry, NormalizedEntryError,
    NormalizedEntryType, TokenUsageInfo, ToolStatus,
    stderr_processor::normalize_stderr_logs,
    utils::{EntryIndexProvider, patch::ConversationPatch},
};

/// Normalize stdout (Pi records) and stderr (plain text) of one Pi process.
pub fn normalize_logs(
    msg_store: Arc<MsgStore>,
    worktree_path: &Path,
) -> Vec<tokio::task::JoinHandle<()>> {
    let entry_index = EntryIndexProvider::start_from(&msg_store);
    let stderr_handle = normalize_stderr_logs(msg_store.clone(), entry_index.clone());

    let worktree_path = worktree_path.to_string_lossy().to_string();
    let stdout_handle = tokio::spawn(async move {
        let mut processor = PiLogProcessor::new(worktree_path, entry_index);
        let mut lines = msg_store
            .stdout_lines_stream()
            .filter_map(|line| futures::future::ready(line.ok()));
        while let Some(line) = lines.next().await {
            let processed = processor.process_line(&line);
            if let Some(session_id) = processed.session_id {
                msg_store.push_session_id(session_id);
            }
            for patch in processed.patches {
                msg_store.push_patch(patch);
            }
        }
    });

    vec![stderr_handle, stdout_handle]
}

/// What one log line produced.
#[derive(Default)]
pub struct ProcessedLine {
    pub patches: Vec<Patch>,
    /// Set the first time Pi reports its session id.
    pub session_id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
}

struct StreamingBlock {
    entry_index: usize,
    kind: BlockKind,
    text: String,
}

struct ToolCallState {
    entry_index: usize,
    tool_name: String,
    action: ActionType,
    status: ToolStatus,
}

impl ToolCallState {
    fn to_entry(&self) -> NormalizedEntry {
        NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::ToolUse {
                tool_name: self.tool_name.clone(),
                action_type: self.action.clone(),
                status: self.status.clone(),
            },
            content: entry_content(&self.tool_name, &self.action),
            metadata: None,
        }
    }
}

struct QuestionState {
    entry_index: usize,
    questions: Vec<AskUserQuestionItem>,
}

impl QuestionState {
    fn to_entry(&self, status: ToolStatus) -> NormalizedEntry {
        NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::ToolUse {
                tool_name: QUESTION_TOOL_NAME.to_string(),
                action_type: ActionType::AskUserQuestion {
                    questions: self.questions.clone(),
                },
                status,
            },
            content: self
                .questions
                .first()
                .map(|item| item.question.clone())
                .unwrap_or_else(|| QUESTION_TOOL_NAME.to_string()),
            metadata: None,
        }
    }
}

/// Stateful converter from log lines to conversation patches.
pub struct PiLogProcessor {
    worktree_path: String,
    entry_index: EntryIndexProvider,
    context_window: Option<u64>,
    session_id_reported: bool,
    streaming_blocks: HashMap<usize, StreamingBlock>,
    tool_calls: HashMap<String, ToolCallState>,
    questions: HashMap<String, QuestionState>,
}

fn plain_entry(entry_type: NormalizedEntryType, content: impl Into<String>) -> NormalizedEntry {
    NormalizedEntry {
        timestamp: None,
        entry_type,
        content: content.into(),
        metadata: None,
    }
}

fn error_entry(content: impl Into<String>) -> NormalizedEntry {
    plain_entry(
        NormalizedEntryType::ErrorMessage {
            error_type: NormalizedEntryError::Other,
        },
        content,
    )
}

fn system_entry(content: impl Into<String>) -> NormalizedEntry {
    plain_entry(NormalizedEntryType::SystemMessage, content)
}

impl PiLogProcessor {
    pub fn new(worktree_path: String, entry_index: EntryIndexProvider) -> Self {
        Self {
            worktree_path,
            entry_index,
            context_window: None,
            session_id_reported: false,
            streaming_blocks: HashMap::new(),
            tool_calls: HashMap::new(),
            questions: HashMap::new(),
        }
    }

    pub fn process_line(&mut self, line: &str) -> ProcessedLine {
        let line = line.trim();
        let mut processed = ProcessedLine::default();
        if line.is_empty() {
            return processed;
        }
        match serde_json::from_str::<PiLogLine>(line) {
            Ok(PiLogLine::Pi(output)) => self.handle_output(output, &mut processed),
            Ok(PiLogLine::Kanban(event)) => self.handle_kanban_event(event, &mut processed.patches),
            Err(_) => processed.patches.push(self.add(system_entry(
                strip_ansi_escapes::strip_str(line).to_string(),
            ))),
        }
        processed
    }

    fn add(&self, entry: NormalizedEntry) -> Patch {
        ConversationPatch::add_normalized_entry(self.entry_index.next(), entry)
    }

    fn handle_output(&mut self, output: PiOutput, processed: &mut ProcessedLine) {
        let patches = &mut processed.patches;
        match output {
            PiOutput::Response(response) => self.handle_response(response, processed),
            PiOutput::MessageStart {
                message: PiMessage::Assistant(_),
            } => self.streaming_blocks.clear(),
            PiOutput::MessageEnd {
                message: PiMessage::User(message),
            } => {
                let text = message.content.text();
                if !text.trim().is_empty() {
                    patches.push(self.add(plain_entry(NormalizedEntryType::UserMessage, text)));
                }
            }
            PiOutput::MessageEnd {
                message: PiMessage::Assistant(message),
            } => self.finish_assistant_message(message, patches),
            PiOutput::MessageUpdate {
                assistant_message_event,
            } => self.handle_message_update(assistant_message_event, patches),
            PiOutput::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => self.start_tool_call(tool_call_id, tool_name, &args, patches),
            PiOutput::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
            } => self.update_tool_call(&tool_call_id, &partial_result, patches),
            PiOutput::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
            } => self.finish_tool_call(&tool_call_id, &result, is_error, patches),
            PiOutput::CompactionStart { reason } => {
                if reason != CompactionReason::Manual {
                    patches.push(self.add(system_entry(format!(
                        "Compacting context ({})…",
                        compaction_reason_label(reason)
                    ))));
                }
            }
            PiOutput::CompactionEnd {
                reason,
                result,
                aborted,
                error_message,
            } => self.finish_compaction(reason, result, aborted, error_message, patches),
            PiOutput::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => patches.push(self.add(system_entry(format!(
                "Retrying after error (attempt {attempt}/{max_attempts}, in {}s): {error_message}",
                delay_ms.div_ceil(1000)
            )))),
            PiOutput::AutoRetryEnd {
                success: false,
                final_error,
            } => patches.push(self.add(error_entry(format!(
                "Retries exhausted: {}",
                final_error.unwrap_or_else(|| "unknown error".to_string())
            )))),
            PiOutput::ExtensionError {
                extension_path,
                event,
                error,
            } => patches.push(self.add(error_entry(format!(
                "Extension error in {event} ({extension_path}): {error}"
            )))),
            PiOutput::ExtensionUiRequest(request) => {
                if let ExtensionUiMethod::Notify {
                    message,
                    notify_type,
                } = request.method
                {
                    let message = strip_ansi_escapes::strip_str(&message).to_string();
                    let entry = match notify_type {
                        Some(NotifyType::Error) => error_entry(message),
                        _ => system_entry(message),
                    };
                    patches.push(self.add(entry));
                }
            }
            _ => {}
        }
    }

    fn handle_response(&mut self, response: RpcResponse, processed: &mut ProcessedLine) {
        if response.command != "get_state" || !response.success {
            return;
        }
        let Ok(state) = response.into_data::<PiSessionState>() else {
            return;
        };
        if let Some(context_window) = state.model.and_then(|model| model.context_window) {
            self.context_window = Some(context_window);
        }
        if !self.session_id_reported
            && let Some(session_id) = state.session_id
        {
            self.session_id_reported = true;
            processed.session_id = Some(session_id);
        }
    }

    fn handle_message_update(&mut self, event: AssistantMessageEvent, patches: &mut Vec<Patch>) {
        match event {
            AssistantMessageEvent::TextDelta {
                content_index,
                delta,
            } => self.append_to_block(content_index, BlockKind::Text, &delta, patches),
            AssistantMessageEvent::ThinkingDelta {
                content_index,
                delta,
            } => self.append_to_block(content_index, BlockKind::Thinking, &delta, patches),
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
            } => self.set_block(content_index, BlockKind::Text, content, patches),
            AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
            } => self.set_block(content_index, BlockKind::Thinking, content, patches),
            AssistantMessageEvent::Other => {}
        }
    }

    fn append_to_block(
        &mut self,
        content_index: usize,
        kind: BlockKind,
        delta: &str,
        patches: &mut Vec<Patch>,
    ) {
        let mut text = self
            .streaming_blocks
            .get(&content_index)
            .map(|block| block.text.clone())
            .unwrap_or_default();
        text.push_str(delta);
        self.set_block(content_index, kind, text, patches);
    }

    /// Show `text` as the content of block `content_index`, adding the entry on first use.
    fn set_block(
        &mut self,
        content_index: usize,
        kind: BlockKind,
        text: String,
        patches: &mut Vec<Patch>,
    ) {
        if text.trim().is_empty() {
            return;
        }
        let entry_type = match kind {
            BlockKind::Text => NormalizedEntryType::AssistantMessage,
            BlockKind::Thinking => NormalizedEntryType::Thinking,
        };
        let entry = plain_entry(entry_type, text.clone());
        match self.streaming_blocks.get_mut(&content_index) {
            Some(block) if block.kind == kind => {
                block.text = text;
                patches.push(ConversationPatch::replace(block.entry_index, entry));
            }
            _ => {
                let entry_index = self.entry_index.next();
                patches.push(ConversationPatch::add_normalized_entry(entry_index, entry));
                self.streaming_blocks.insert(
                    content_index,
                    StreamingBlock {
                        entry_index,
                        kind,
                        text,
                    },
                );
            }
        }
    }

    fn finish_assistant_message(&mut self, message: AssistantMessage, patches: &mut Vec<Patch>) {
        for (content_index, block) in message.content.into_iter().enumerate() {
            match block {
                ContentBlock::Text { text } => {
                    self.set_block(content_index, BlockKind::Text, text, patches)
                }
                ContentBlock::Thinking { thinking } => {
                    self.set_block(content_index, BlockKind::Thinking, thinking, patches)
                }
                ContentBlock::ToolCall | ContentBlock::Other => {}
            }
        }
        self.streaming_blocks.clear();

        if let Some(total_tokens) = message
            .usage
            .map(|usage| usage.total_tokens)
            .filter(|tokens| *tokens > 0)
            && let Some(context_window) = self.context_window
        {
            patches.push(self.add(token_usage_entry(total_tokens, context_window)));
        }

        match message.stop_reason {
            Some(StopReason::Error) => {
                let reason = message
                    .error_message
                    .unwrap_or_else(|| "Pi stopped with an error".to_string());
                patches.push(self.add(error_entry(reason)));
            }
            Some(StopReason::Aborted) => patches.push(self.add(system_entry("Run aborted"))),
            _ => {}
        }
    }

    fn start_tool_call(
        &mut self,
        tool_call_id: String,
        tool_name: String,
        args: &serde_json::Value,
        patches: &mut Vec<Patch>,
    ) {
        let state = ToolCallState {
            entry_index: self.entry_index.next(),
            action: action_for_tool(&tool_name, args, &self.worktree_path),
            tool_name,
            status: ToolStatus::Created,
        };
        patches.push(ConversationPatch::add_normalized_entry(
            state.entry_index,
            state.to_entry(),
        ));
        self.tool_calls.insert(tool_call_id, state);
    }

    fn update_tool_call(
        &mut self,
        tool_call_id: &str,
        partial_result: &serde_json::Value,
        patches: &mut Vec<Patch>,
    ) {
        if let Some(state) = self.tool_calls.get_mut(tool_call_id) {
            apply_partial_result(&mut state.action, partial_result);
            patches.push(ConversationPatch::replace(
                state.entry_index,
                state.to_entry(),
            ));
        }
    }

    fn finish_tool_call(
        &mut self,
        tool_call_id: &str,
        result: &serde_json::Value,
        is_error: bool,
        patches: &mut Vec<Patch>,
    ) {
        if let Some(mut state) = self.tool_calls.remove(tool_call_id) {
            apply_final_result(&mut state.action, result, is_error);
            state.status = if is_error {
                ToolStatus::Failed
            } else {
                ToolStatus::Success
            };
            patches.push(ConversationPatch::replace(
                state.entry_index,
                state.to_entry(),
            ));
        }
    }

    /// Manual compaction (`/compact`) is reported by the command result instead.
    fn finish_compaction(
        &mut self,
        reason: CompactionReason,
        result: Option<CompactionResult>,
        aborted: bool,
        error_message: Option<String>,
        patches: &mut Vec<Patch>,
    ) {
        if reason == CompactionReason::Manual || aborted {
            return;
        }
        let entry = match (result, error_message) {
            (Some(result), _) => system_entry(format_compaction(&result)),
            (None, Some(message)) => error_entry(message),
            (None, None) => return,
        };
        patches.push(self.add(entry));
    }

    fn handle_kanban_event(&mut self, event: KanbanLogEvent, patches: &mut Vec<Patch>) {
        match event {
            KanbanLogEvent::KanbanCommandResult {
                success, markdown, ..
            } => {
                let entry = if success {
                    plain_entry(NormalizedEntryType::AssistantMessage, markdown)
                } else {
                    error_entry(markdown)
                };
                patches.push(self.add(entry));
            }
            KanbanLogEvent::KanbanQuestionRequested {
                request_id,
                approval_id,
                questions,
            } => {
                let state = QuestionState {
                    entry_index: self.entry_index.next(),
                    questions,
                };
                patches.push(ConversationPatch::add_normalized_entry(
                    state.entry_index,
                    state.to_entry(ToolStatus::PendingApproval { approval_id }),
                ));
                self.questions.insert(request_id, state);
            }
            KanbanLogEvent::KanbanQuestionResolved { request_id, status } => {
                self.resolve_question(&request_id, &status, patches)
            }
            KanbanLogEvent::KanbanQuestionCancelled { request_id } => {
                self.withdraw_question(&request_id, patches)
            }
            KanbanLogEvent::KanbanNotice { message } => {
                patches.push(self.add(system_entry(message)))
            }
            KanbanLogEvent::KanbanError { message } => patches.push(self.add(error_entry(message))),
        }
    }

    fn withdraw_question(&mut self, request_id: &str, patches: &mut Vec<Patch>) {
        let Some(state) = self.questions.remove(request_id) else {
            return;
        };
        patches.push(ConversationPatch::replace(
            state.entry_index,
            state.to_entry(ToolStatus::Denied {
                reason: Some("Run stopped".to_string()),
            }),
        ));
    }

    fn resolve_question(
        &mut self,
        request_id: &str,
        status: &QuestionStatus,
        patches: &mut Vec<Patch>,
    ) {
        let Some(state) = self.questions.remove(request_id) else {
            return;
        };
        patches.push(ConversationPatch::replace(
            state.entry_index,
            state.to_entry(ToolStatus::from_question_status(status)),
        ));
        if let QuestionStatus::Answered { answers } = status {
            patches.push(self.add(answered_questions_entry(answers)));
        }
    }
}

fn compaction_reason_label(reason: CompactionReason) -> &'static str {
    match reason {
        CompactionReason::Manual => "manual",
        CompactionReason::Threshold => "context nearly full",
        CompactionReason::Overflow => "context overflow",
    }
}

fn token_usage_entry(total_tokens: u64, context_window: u64) -> NormalizedEntry {
    let saturate = |value: u64| u32::try_from(value).unwrap_or(u32::MAX);
    plain_entry(
        NormalizedEntryType::TokenUsageInfo(TokenUsageInfo {
            total_tokens: saturate(total_tokens),
            model_context_window: saturate(context_window),
        }),
        format!("Tokens used: {total_tokens} / Context window: {context_window}"),
    )
}

fn answered_questions_entry(answers: &[QuestionAnswer]) -> NormalizedEntry {
    let plural = if answers.len() == 1 { "" } else { "s" };
    plain_entry(
        NormalizedEntryType::UserAnsweredQuestions {
            answers: answers
                .iter()
                .map(|answer| AnsweredQuestion {
                    question: answer.question.clone(),
                    answer: answer.answer.clone(),
                })
                .collect(),
        },
        format!("Answered {} question{plural}", answers.len()),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::logs::utils::patch::extract_normalized_entry_from_patch;

    const TOOL_TURN: &str = include_str!("fixtures/tool_turn.jsonl");
    const PROVIDER_ERROR_TURN: &str = include_str!("fixtures/provider_error_turn.jsonl");
    const EDIT_WRITE_TURN: &str = include_str!("fixtures/edit_write_turn.jsonl");
    const SKILL_AND_QUICK_COMMANDS: &str =
        include_str!("fixtures/skill_turn_and_quick_commands.jsonl");
    const EXTENSION_DIALOGS: &str = include_str!("fixtures/extension_dialogs.jsonl");

    /// Final conversation after replaying `lines`: entries by index, last write wins.
    struct Replay {
        entries: Vec<NormalizedEntry>,
        session_id: Option<String>,
    }

    fn replay(lines: &str) -> Replay {
        let mut processor =
            PiLogProcessor::new("/tmp/pi-probe".to_string(), EntryIndexProvider::test_new());
        let mut entries: Vec<Option<NormalizedEntry>> = Vec::new();
        let mut session_id = None;
        for line in lines.lines() {
            let processed = processor.process_line(line);
            session_id = session_id.or(processed.session_id);
            for patch in processed.patches {
                let (index, entry) =
                    extract_normalized_entry_from_patch(&patch).expect("normalized entry patch");
                if entries.len() <= index {
                    entries.resize(index + 1, None);
                }
                entries[index] = Some(entry);
            }
        }
        Replay {
            entries: entries
                .into_iter()
                .map(|entry| entry.expect("no index gaps"))
                .collect(),
            session_id,
        }
    }

    fn kinds(replay: &Replay) -> Vec<String> {
        replay
            .entries
            .iter()
            .map(|entry| match &entry.entry_type {
                NormalizedEntryType::UserMessage => "user".to_string(),
                NormalizedEntryType::AssistantMessage => "assistant".to_string(),
                NormalizedEntryType::Thinking => "thinking".to_string(),
                NormalizedEntryType::SystemMessage => "system".to_string(),
                NormalizedEntryType::ErrorMessage { .. } => "error".to_string(),
                NormalizedEntryType::TokenUsageInfo(_) => "usage".to_string(),
                NormalizedEntryType::ToolUse { tool_name, .. } => format!("tool:{tool_name}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn tool_turn_renders_thinking_tools_answer_and_usage_in_order() {
        let replay = replay(TOOL_TURN);
        assert_eq!(
            kinds(&replay),
            [
                "user",
                "thinking",
                "usage",
                "tool:bash",
                "tool:read",
                "thinking",
                "assistant",
                "usage"
            ]
        );
        assert_eq!(
            replay.session_id.as_deref(),
            Some("01a272b8-f17d-701c-b37e-aa38f99682ce")
        );
    }

    #[test]
    fn streamed_text_is_replaced_by_the_authoritative_message_end() {
        let replay = replay(TOOL_TURN);
        let assistant = &replay.entries[6];
        assert_eq!(assistant.content, "Done.");
        let thinking = &replay.entries[1];
        assert!(
            thinking
                .content
                .starts_with("The user wants me to:\n1. Use bash tool")
        );
    }

    #[test]
    fn streaming_deltas_grow_a_single_entry() {
        let mut processor = PiLogProcessor::new("/w".to_string(), EntryIndexProvider::test_new());
        processor.process_line(r#"{"type":"message_start","message":{"role":"assistant","content":[],"stopReason":"pending"}}"#);
        let delta = |text: &str| {
            json!({"type":"message_update","usage":{"totalTokens":0},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":text}}).to_string()
        };
        let first = processor.process_line(&delta("Hel")).patches;
        let second = processor.process_line(&delta("lo")).patches;
        let (first_index, first_entry) = extract_normalized_entry_from_patch(&first[0]).unwrap();
        let (second_index, second_entry) = extract_normalized_entry_from_patch(&second[0]).unwrap();
        assert_eq!(first_index, second_index);
        assert_eq!(first_entry.content, "Hel");
        assert_eq!(second_entry.content, "Hello");
    }

    #[test]
    fn bash_and_read_tools_are_completed_with_results() {
        let replay = replay(TOOL_TURN);
        let NormalizedEntryType::ToolUse {
            action_type,
            status,
            ..
        } = &replay.entries[3].entry_type
        else {
            panic!("expected tool use");
        };
        assert!(matches!(status, ToolStatus::Success));
        let ActionType::CommandRun {
            command, result, ..
        } = action_type
        else {
            panic!("expected command run");
        };
        assert_eq!(command, "cat a.txt");
        assert_eq!(result.as_ref().unwrap().output.as_deref(), Some("hello\n"));

        let NormalizedEntryType::ToolUse {
            action_type,
            status,
            ..
        } = &replay.entries[4].entry_type
        else {
            panic!("expected tool use");
        };
        assert!(matches!(status, ToolStatus::Success));
        assert!(matches!(action_type, ActionType::FileRead { path } if path == "a.txt"));
    }

    #[test]
    fn usage_entry_uses_the_context_window_from_get_state() {
        let replay = replay(TOOL_TURN);
        let NormalizedEntryType::TokenUsageInfo(info) = &replay.entries[7].entry_type else {
            panic!("expected usage");
        };
        assert_eq!(info.total_tokens, 9872);
        assert_eq!(info.model_context_window, 200000);
    }

    #[test]
    fn edit_and_write_become_file_edits() {
        let replay = replay(EDIT_WRITE_TURN);
        let edits: Vec<&NormalizedEntry> = replay
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.entry_type,
                    NormalizedEntryType::ToolUse {
                        action_type: ActionType::FileEdit { .. },
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(edits.len(), 2);
        let NormalizedEntryType::ToolUse {
            action_type: ActionType::FileEdit { path, changes },
            ..
        } = &edits[1].entry_type
        else {
            unreachable!()
        };
        assert_eq!(path, "b.txt");
        assert!(
            matches!(&changes[..], [crate::logs::FileChange::Edit { unified_diff, .. }] if unified_diff.contains("+three"))
        );
    }

    #[test]
    fn provider_error_becomes_an_error_entry() {
        let replay = replay(PROVIDER_ERROR_TURN);
        let errors: Vec<&NormalizedEntry> = replay
            .entries
            .iter()
            .filter(|entry| matches!(entry.entry_type, NormalizedEntryType::ErrorMessage { .. }))
            .collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].content,
            "Validation error: The provided model identifier is invalid."
        );
    }

    #[test]
    fn expanded_skill_prompt_and_answer_are_rendered_and_manual_compaction_is_left_to_the_command_result()
     {
        let replay = replay(SKILL_AND_QUICK_COMMANDS);
        let kinds = kinds(&replay);
        assert_eq!(kinds.first().map(String::as_str), Some("user"));
        assert!(kinds.contains(&"assistant".to_string()));
        // compaction_start/_end with reason "manual" produce no entries of their own.
        assert!(
            !replay
                .entries
                .iter()
                .any(|entry| entry.content.contains("Compact"))
        );
        assert!(
            !replay
                .entries
                .iter()
                .any(|entry| entry.content.contains("Nothing to compact"))
        );
    }

    #[test]
    fn notify_is_logged_and_other_extension_ui_records_are_ignored() {
        let replay = replay(EXTENSION_DIALOGS);
        let contents: Vec<(&str, &NormalizedEntryType)> = replay
            .entries
            .iter()
            .map(|entry| (entry.content.as_str(), &entry.entry_type))
            .collect();
        assert!(
            contents
                .iter()
                .all(|(_, entry_type)| matches!(entry_type, NormalizedEntryType::SystemMessage))
        );
        assert!(
            replay
                .entries
                .iter()
                .any(|entry| entry.content.starts_with("got {"))
        );
        assert_eq!(
            replay.entries.len(),
            3,
            "two startup notices and the final notify"
        );
    }

    // Shapes below follow docs/json.md (auto retry, compaction) of pi 1.7.0.
    #[test]
    fn auto_retry_and_automatic_compaction_are_rendered() {
        let replay = replay(concat!(
            r#"{"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":2000,"errorMessage":"529 overloaded"}"#,
            "\n",
            r#"{"type":"auto_retry_end","success":false,"attempt":3,"finalError":"529 overloaded"}"#,
            "\n",
            r#"{"type":"compaction_start","reason":"threshold"}"#,
            "\n",
            r#"{"type":"compaction_end","reason":"threshold","result":{"summary":"Summary of conversation...","firstKeptEntryId":"abc123","tokensBefore":150000,"estimatedTokensAfter":32000},"aborted":false,"willRetry":false}"#,
            "\n",
            r#"{"type":"extension_error","extensionPath":"/path/ext.ts","event":"tool_call","error":"boom"}"#,
            "\n",
        ));
        let contents: Vec<&str> = replay
            .entries
            .iter()
            .map(|entry| entry.content.as_str())
            .collect();
        assert_eq!(
            contents,
            [
                "Retrying after error (attempt 1/3, in 2s): 529 overloaded",
                "Retries exhausted: 529 overloaded",
                "Compacting context (context nearly full)…",
                "**Context compacted:** 150000 → ~32000 tokens\n\nSummary of conversation...",
                "Extension error in tool_call (/path/ext.ts): boom",
            ]
        );
        assert_eq!(
            kinds(&replay),
            ["system", "error", "system", "system", "error"]
        );
    }

    #[test]
    fn question_lifecycle_adds_pending_tool_then_resolves_it() {
        let requested = KanbanLogEvent::KanbanQuestionRequested {
            request_id: "req-1".to_string(),
            approval_id: "approval-1".to_string(),
            questions: vec![AskUserQuestionItem {
                question: "Pick one".to_string(),
                header: "Pi".to_string(),
                options: vec![],
                multi_select: false,
            }],
        };
        let resolved = KanbanLogEvent::KanbanQuestionResolved {
            request_id: "req-1".to_string(),
            status: QuestionStatus::Answered {
                answers: vec![QuestionAnswer {
                    question: "Pick one".to_string(),
                    answer: vec!["Beta".to_string()],
                }],
            },
        };
        let mut processor = PiLogProcessor::new("/w".to_string(), EntryIndexProvider::test_new());
        let requested_patches = processor
            .process_line(&requested.to_log_line().unwrap())
            .patches;
        let (index, pending) = extract_normalized_entry_from_patch(&requested_patches[0]).unwrap();
        let NormalizedEntryType::ToolUse {
            tool_name,
            status,
            action_type,
        } = &pending.entry_type
        else {
            panic!("expected tool use");
        };
        assert_eq!(tool_name, "AskUserQuestion");
        assert!(
            matches!(status, ToolStatus::PendingApproval { approval_id } if approval_id == "approval-1")
        );
        assert!(
            matches!(action_type, ActionType::AskUserQuestion { questions } if questions.len() == 1)
        );

        let resolved_patches = processor
            .process_line(&resolved.to_log_line().unwrap())
            .patches;
        let (resolved_index, answered_tool) =
            extract_normalized_entry_from_patch(&resolved_patches[0]).unwrap();
        assert_eq!(resolved_index, index);
        assert!(matches!(
            &answered_tool.entry_type,
            NormalizedEntryType::ToolUse {
                status: ToolStatus::Success,
                ..
            }
        ));
        let (_, summary) = extract_normalized_entry_from_patch(&resolved_patches[1]).unwrap();
        assert!(
            matches!(&summary.entry_type, NormalizedEntryType::UserAnsweredQuestions { answers } if answers[0].answer == ["Beta"])
        );
    }

    #[test]
    fn stopping_the_run_denies_the_pending_question_and_notices_are_system_messages() {
        let requested = KanbanLogEvent::KanbanQuestionRequested {
            request_id: "req-1".to_string(),
            approval_id: "approval-1".to_string(),
            questions: vec![],
        };
        let cancelled = KanbanLogEvent::KanbanQuestionCancelled {
            request_id: "req-1".to_string(),
        };
        let notice = KanbanLogEvent::KanbanNotice {
            message: "Pi extension asked \"Pick one\"; cancelled it".to_string(),
        };
        let mut processor = PiLogProcessor::new("/w".to_string(), EntryIndexProvider::test_new());
        processor.process_line(&requested.to_log_line().unwrap());
        let withdrawn = processor
            .process_line(&cancelled.to_log_line().unwrap())
            .patches;
        let (_, entry) = extract_normalized_entry_from_patch(&withdrawn[0]).unwrap();
        assert!(matches!(
            entry.entry_type,
            NormalizedEntryType::ToolUse {
                status: ToolStatus::Denied { .. },
                ..
            }
        ));
        let noticed = processor
            .process_line(&notice.to_log_line().unwrap())
            .patches;
        let (_, entry) = extract_normalized_entry_from_patch(&noticed[0]).unwrap();
        assert!(matches!(
            entry.entry_type,
            NormalizedEntryType::SystemMessage
        ));
    }

    #[test]
    fn command_results_and_executor_errors_are_rendered() {
        let replay = replay(&format!(
            "{}\n{}\n{}\n",
            KanbanLogEvent::KanbanCommandResult {
                command: "session".into(),
                success: true,
                markdown: "**Session** `x`".into()
            }
            .to_log_line()
            .unwrap(),
            KanbanLogEvent::KanbanCommandResult {
                command: "compact".into(),
                success: false,
                markdown: "Nothing to compact (session too small)".into()
            }
            .to_log_line()
            .unwrap(),
            KanbanLogEvent::KanbanError {
                message: "Pi exited before answering the command".into()
            }
            .to_log_line()
            .unwrap(),
        ));
        assert_eq!(kinds(&replay), ["assistant", "error", "error"]);
    }

    #[test]
    fn non_json_lines_are_kept_as_system_messages_and_unknown_events_are_dropped() {
        let mut processor = PiLogProcessor::new("/w".to_string(), EntryIndexProvider::test_new());
        assert_eq!(
            processor
                .process_line("Warning: something on stdout")
                .patches
                .len(),
            1
        );
        assert!(
            processor
                .process_line(r#"{"type":"queue_update","steering":[],"followUp":[]}"#)
                .patches
                .is_empty()
        );
        assert!(processor.process_line("").patches.is_empty());
    }

    #[test]
    fn every_captured_record_parses_as_a_known_log_line() {
        for fixture in [
            TOOL_TURN,
            PROVIDER_ERROR_TURN,
            EDIT_WRITE_TURN,
            SKILL_AND_QUICK_COMMANDS,
            EXTENSION_DIALOGS,
        ] {
            for line in fixture.lines() {
                let parsed: Result<PiLogLine, _> = serde_json::from_str(line);
                assert!(parsed.is_ok(), "unparseable: {line}");
                let value: Value = serde_json::from_str(line).unwrap();
                assert!(value.get("type").is_some());
            }
        }
    }
}
