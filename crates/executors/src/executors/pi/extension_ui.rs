//! Maps Pi extension UI dialogs onto kanban's question flow.
//!
//! Extensions can ask the user things through `ctx.ui.select/confirm/input/editor`.
//! In RPC mode Pi sends an `extension_ui_request` and blocks until the client
//! answers. Each dialog becomes one `AskUserQuestion` waiting in the chat
//! banner (`ExecutorApprovalService::create_question_approval`); the answer is
//! translated back into an `extension_ui_response`.
//!
//! Fire-and-forget methods (`notify`, `setStatus`, ...) need no answer here;
//! `notify` is rendered by the log normalizer, the rest is ignored.

use std::{sync::Arc, time::Duration};

use tokio_util::sync::CancellationToken;
use workspace_utils::approvals::{QuestionAnswer, QuestionStatus};

use super::protocol::{ExtensionUiMethod, ExtensionUiRequest, ExtensionUiResponse, KanbanLogEvent};
use crate::{
    approvals::ExecutorApprovalService,
    executors::{ExecutorError, codex::client::LogWriter},
    logs::{AskUserQuestionItem, AskUserQuestionOption},
};

const QUESTION_TOOL_NAME: &str = "AskUserQuestion";
const QUESTION_HEADER: &str = "Pi";
const CONFIRM_YES: &str = "Yes";
const CONFIRM_NO: &str = "No";

/// What kind of answer the dialog expects back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DialogKind {
    Select { options: Vec<String> },
    Confirm,
    FreeText,
}

/// A dialog request translated into a kanban question.
///
/// ```ignore
/// let dialog = DialogQuestion::from_request(&request).expect("dialog method");
/// let response = dialog.response_for(&request.id, &answers);
/// ```
#[derive(Debug, Clone)]
pub struct DialogQuestion {
    pub question: AskUserQuestionItem,
    kind: DialogKind,
    pub timeout: Option<Duration>,
}

impl DialogQuestion {
    /// `None` for fire-and-forget methods.
    pub fn from_request(request: &ExtensionUiRequest) -> Option<Self> {
        match &request.method {
            ExtensionUiMethod::Select {
                title,
                options,
                timeout,
            } => Some(Self::new(
                title.clone(),
                options.clone(),
                DialogKind::Select {
                    options: options.clone(),
                },
                *timeout,
            )),
            ExtensionUiMethod::Confirm {
                title,
                message,
                timeout,
            } => {
                let question = match message.as_deref().filter(|text| !text.is_empty()) {
                    Some(message) => format!("{title}\n{message}"),
                    None => title.clone(),
                };
                Some(Self::new(
                    question,
                    vec![CONFIRM_YES.to_string(), CONFIRM_NO.to_string()],
                    DialogKind::Confirm,
                    *timeout,
                ))
            }
            ExtensionUiMethod::Input { title, timeout }
            | ExtensionUiMethod::Editor { title, timeout } => Some(Self::new(
                title.clone(),
                vec![],
                DialogKind::FreeText,
                *timeout,
            )),
            ExtensionUiMethod::Notify { .. } | ExtensionUiMethod::Ignored => None,
        }
    }

    fn new(
        question: String,
        option_labels: Vec<String>,
        kind: DialogKind,
        timeout_milliseconds: Option<u64>,
    ) -> Self {
        Self {
            question: AskUserQuestionItem {
                question,
                header: QUESTION_HEADER.to_string(),
                options: option_labels
                    .into_iter()
                    .map(|label| AskUserQuestionOption {
                        label,
                        description: String::new(),
                    })
                    .collect(),
                multi_select: false,
            },
            kind,
            timeout: timeout_milliseconds.map(Duration::from_millis),
        }
    }

    /// Translate the user's answers into Pi's response. Anything that is not a
    /// valid answer for the dialog cancels it.
    pub fn response_for(
        &self,
        request_id: &str,
        answers: &[QuestionAnswer],
    ) -> ExtensionUiResponse {
        let answer = answers
            .first()
            .and_then(|question_answer| question_answer.answer.first())
            .map(String::as_str);
        let Some(answer) = answer.map(str::trim).filter(|text| !text.is_empty()) else {
            return ExtensionUiResponse::cancelled(request_id);
        };
        match &self.kind {
            DialogKind::Select { options } if options.iter().any(|option| option == answer) => {
                ExtensionUiResponse::value(request_id, answer)
            }
            DialogKind::Confirm if answer == CONFIRM_YES => {
                ExtensionUiResponse::confirmed(request_id, true)
            }
            DialogKind::Confirm if answer == CONFIRM_NO => {
                ExtensionUiResponse::confirmed(request_id, false)
            }
            DialogKind::FreeText => ExtensionUiResponse::value(request_id, answer),
            DialogKind::Select { .. } | DialogKind::Confirm => {
                ExtensionUiResponse::cancelled(request_id)
            }
        }
    }
}

/// Answers extension dialogs on behalf of the kanban user.
pub struct ExtensionUiHandler {
    approvals: Option<Arc<dyn ExecutorApprovalService>>,
    log_writer: LogWriter,
    cancel: CancellationToken,
}

impl ExtensionUiHandler {
    pub fn new(
        approvals: Option<Arc<dyn ExecutorApprovalService>>,
        log_writer: LogWriter,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            approvals,
            log_writer,
            cancel,
        }
    }

    /// The response to send to Pi, or `None` when the request needs no answer.
    pub async fn respond_to(&self, request: &ExtensionUiRequest) -> Option<ExtensionUiResponse> {
        let dialog = DialogQuestion::from_request(request)?;
        let response = match self.ask_user(&request.id, &dialog).await {
            Ok(QuestionStatus::Answered { answers }) => dialog.response_for(&request.id, &answers),
            Ok(QuestionStatus::TimedOut) => ExtensionUiResponse::cancelled(&request.id),
            Err(error) => {
                tracing::warn!("Cancelling Pi extension dialog {}: {error}", request.id);
                self.log_event(&KanbanLogEvent::KanbanQuestionResolved {
                    request_id: request.id.clone(),
                    status: QuestionStatus::TimedOut,
                })
                .await;
                ExtensionUiResponse::cancelled(&request.id)
            }
        };
        Some(response)
    }

    async fn ask_user(
        &self,
        request_id: &str,
        dialog: &DialogQuestion,
    ) -> Result<QuestionStatus, ExecutorError> {
        let approvals = self
            .approvals
            .as_ref()
            .ok_or(crate::approvals::ExecutorApprovalError::ServiceUnavailable)?;
        let approval_id = approvals
            .create_question_approval(QUESTION_TOOL_NAME, 1)
            .await?;
        self.log_event(&KanbanLogEvent::KanbanQuestionRequested {
            request_id: request_id.to_string(),
            approval_id: approval_id.clone(),
            questions: vec![dialog.question.clone()],
        })
        .await;

        let wait_cancel = self.cancel.child_token();
        let timeout_timer = dialog.timeout.map(|timeout| {
            let wait_cancel = wait_cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(timeout).await;
                wait_cancel.cancel();
            })
        });
        let wait_result = approvals
            .wait_question_answer(&approval_id, wait_cancel)
            .await;
        if let Some(timer) = timeout_timer {
            timer.abort();
        }

        let status = match wait_result {
            Ok(status) => status,
            // Pi's dialog timeout cancelled the wait while the run itself is still going.
            Err(crate::approvals::ExecutorApprovalError::Cancelled)
                if !self.cancel.is_cancelled() =>
            {
                QuestionStatus::TimedOut
            }
            Err(error) => return Err(error.into()),
        };
        self.log_event(&KanbanLogEvent::KanbanQuestionResolved {
            request_id: request_id.to_string(),
            status: status.clone(),
        })
        .await;
        Ok(status)
    }

    async fn log_event(&self, event: &KanbanLogEvent) {
        match event.to_log_line() {
            Ok(line) => {
                if let Err(error) = self.log_writer.log_raw(&line).await {
                    tracing::warn!("Failed to log Pi question event: {error}");
                }
            }
            Err(error) => tracing::warn!("Failed to serialize Pi question event: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::executors::pi::protocol::PiOutput;

    fn parse_request(value: serde_json::Value) -> ExtensionUiRequest {
        match serde_json::from_value(value).expect("valid Pi record") {
            PiOutput::ExtensionUiRequest(request) => request,
            other => panic!("expected extension_ui_request, got {other:?}"),
        }
    }

    fn answered(question: &str, answer: &str) -> Vec<QuestionAnswer> {
        vec![QuestionAnswer {
            question: question.to_string(),
            answer: vec![answer.to_string()],
        }]
    }

    // Captured from a probe of pi 1.7.0 with an extension calling ctx.ui.select/confirm/input.
    fn select_request() -> ExtensionUiRequest {
        parse_request(json!({
            "type": "extension_ui_request",
            "id": "6c299a9e-dbf4-4e28-b576-59f580620e25",
            "method": "select",
            "title": "Pick one",
            "options": ["Alpha", "Beta"],
            "timeout": 60000
        }))
    }

    fn confirm_request() -> ExtensionUiRequest {
        parse_request(json!({
            "type": "extension_ui_request",
            "id": "aebbabea-7900-4d19-b00c-c048f0ff6388",
            "method": "confirm",
            "title": "Sure?",
            "message": "Really sure about Beta",
            "timeout": 60000
        }))
    }

    fn input_request() -> ExtensionUiRequest {
        parse_request(json!({
            "type": "extension_ui_request",
            "id": "ac997fd4-968f-4ce0-be97-73320840dc1e",
            "method": "input",
            "title": "Your name",
            "placeholder": "type here"
        }))
    }

    #[test]
    fn select_becomes_question_with_pi_options_and_timeout() {
        let dialog = DialogQuestion::from_request(&select_request()).unwrap();
        assert_eq!(dialog.question.question, "Pick one");
        let labels: Vec<&str> = dialog
            .question
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        assert_eq!(labels, ["Alpha", "Beta"]);
        assert_eq!(dialog.timeout, Some(Duration::from_millis(60000)));
    }

    #[test]
    fn select_answer_becomes_value_response() {
        let request = select_request();
        let dialog = DialogQuestion::from_request(&request).unwrap();
        let response = dialog.response_for(&request.id, &answered("Pick one", "Beta"));
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({"id": request.id, "value": "Beta"})
        );
    }

    #[test]
    fn select_answer_outside_the_options_cancels_the_dialog() {
        let request = select_request();
        let dialog = DialogQuestion::from_request(&request).unwrap();
        let response = dialog.response_for(&request.id, &answered("Pick one", "Gamma"));
        assert_eq!(response, ExtensionUiResponse::cancelled(&request.id));
    }

    #[test]
    fn confirm_becomes_yes_no_question_including_the_message() {
        let dialog = DialogQuestion::from_request(&confirm_request()).unwrap();
        assert_eq!(dialog.question.question, "Sure?\nReally sure about Beta");
        let labels: Vec<&str> = dialog
            .question
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        assert_eq!(labels, ["Yes", "No"]);
    }

    #[test]
    fn confirm_answers_become_confirmed_flag() {
        let request = confirm_request();
        let dialog = DialogQuestion::from_request(&request).unwrap();
        let yes = dialog.response_for(&request.id, &answered("Sure?", "Yes"));
        let no = dialog.response_for(&request.id, &answered("Sure?", "No"));
        assert_eq!(
            serde_json::to_value(&yes).unwrap(),
            json!({"id": request.id, "confirmed": true})
        );
        assert_eq!(
            serde_json::to_value(&no).unwrap(),
            json!({"id": request.id, "confirmed": false})
        );
    }

    #[test]
    fn input_is_a_free_text_question_without_options() {
        let request = input_request();
        let dialog = DialogQuestion::from_request(&request).unwrap();
        assert!(dialog.question.options.is_empty());
        assert_eq!(dialog.timeout, None);
        let response = dialog.response_for(&request.id, &answered("Your name", "  Bob "));
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({"id": request.id, "value": "Bob"})
        );
    }

    #[test]
    fn missing_or_blank_answer_cancels_the_dialog() {
        let request = input_request();
        let dialog = DialogQuestion::from_request(&request).unwrap();
        assert_eq!(
            dialog.response_for(&request.id, &[]),
            ExtensionUiResponse::cancelled(&request.id)
        );
        assert_eq!(
            dialog.response_for(&request.id, &answered("Your name", "   ")),
            ExtensionUiResponse::cancelled(&request.id)
        );
    }

    #[test]
    fn fire_and_forget_methods_are_not_questions() {
        for record in [
            json!({"type":"extension_ui_request","id":"1","method":"notify","message":"hi","notifyType":"info"}),
            json!({"type":"extension_ui_request","id":"2","method":"setStatus","statusKey":"k","statusText":"t"}),
            json!({"type":"extension_ui_request","id":"3","method":"setWidget","widgetKey":"k"}),
            json!({"type":"extension_ui_request","id":"4","method":"setTitle","title":"t"}),
            json!({"type":"extension_ui_request","id":"5","method":"set_editor_text","text":"t"}),
        ] {
            assert!(DialogQuestion::from_request(&parse_request(record)).is_none());
        }
    }

    #[test]
    fn serialized_response_is_a_full_extension_ui_response_command() {
        use crate::executors::pi::protocol::{PiCommand, RpcRequest};
        let command = PiCommand::ExtensionUiResponse(ExtensionUiResponse::cancelled("abc"));
        let line = serde_json::to_value(RpcRequest {
            id: None,
            command: &command,
        })
        .unwrap();
        assert_eq!(
            line,
            json!({"type": "extension_ui_response", "id": "abc", "cancelled": true})
        );
    }
}
