//! What one Pi process does for one kanban run.
//!
//! A run either sends a prompt and waits for the agent to settle, or executes a
//! kanban-handled slash command (`/compact`, `/session`, `/name`, `/export`)
//! through Pi's RPC API without starting an agent turn. Afterwards Pi is asked
//! to shut down and the container is told how the run ended.

use std::sync::Arc;

use serde::de::DeserializeOwned;

use super::{
    protocol::{
        CompactionResult, ExportResult, KanbanLogEvent, PiCommand, PiSessionState,
        PromptDisposition, PromptResult, SessionStats,
    },
    rpc_client::{PiRpcClient, RunProgress},
    slash_commands::{BuiltInCommand, format_compaction, format_session_stats},
};
use crate::executors::{ExecutorError, ExecutorExitResult, codex::jsonrpc::ExitSignalSender};

/// The single thing a Pi process is started for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAction {
    /// Send this text as a prompt; Pi expands skills, prompt templates and extension commands.
    Prompt(String),
    /// Run a kanban-handled slash command.
    BuiltInCommand(BuiltInCommand),
}

impl SessionAction {
    /// Built-in slash commands run as quick commands, everything else is a prompt.
    ///
    /// `prompt_with_appended_text` is the user's prompt plus the configured `append_prompt`.
    pub fn from_prompt(user_prompt: &str, prompt_with_appended_text: String) -> Self {
        match BuiltInCommand::parse(user_prompt) {
            Some(command) => Self::BuiltInCommand(command),
            None => Self::Prompt(prompt_with_appended_text),
        }
    }
}

/// Run `action` to completion, shut Pi down and report the outcome through `exit_signal`.
///
/// After a failed run Pi is only asked to shut down, not waited for: the container kills
/// the process group once the failure is reported.
pub async fn run_session(
    client: Arc<PiRpcClient>,
    action: SessionAction,
    exit_signal: ExitSignalSender,
) {
    let exit_result = match perform(&client, action).await {
        Ok(()) if client.latest_run_errored() => {
            client.close_input().await;
            ExecutorExitResult::Failure
        }
        Ok(()) => {
            client.shutdown().await;
            ExecutorExitResult::Success
        }
        Err(error) => {
            tracing::error!("Pi session failed: {error}");
            KanbanLogEvent::KanbanError {
                message: error.to_string(),
            }
            .write(client.log_writer())
            .await;
            client.close_input().await;
            ExecutorExitResult::Failure
        }
    };
    exit_signal.send_exit_signal(exit_result).await;
}

async fn perform(client: &PiRpcClient, action: SessionAction) -> Result<(), ExecutorError> {
    // The `get_state` response is logged; normalization reads the session id from it.
    let state = client.request(&PiCommand::GetState).await?;
    if !state.success {
        return Err(state.into_error());
    }
    match action {
        SessionAction::Prompt(message) => run_prompt(client, message).await,
        SessionAction::BuiltInCommand(command) => run_built_in_command(client, &command).await,
    }
}

async fn run_prompt(client: &PiRpcClient, message: String) -> Result<(), ExecutorError> {
    let baseline = client.progress();
    let response = client.request(&PiCommand::Prompt { message }).await?;
    let prompt_result: PromptResult = response.into_data()?;
    if prompt_result.disposition == PromptDisposition::Handled
        && !agent_run_in_flight(client, baseline).await?
    {
        return Ok(());
    }
    client.wait_for_settled(baseline).await;
    if client.progress().settled_runs <= baseline.settled_runs {
        return Err(ExecutorError::Io(std::io::Error::other(
            "Pi exited before the run settled",
        )));
    }
    Ok(())
}

/// Whether an agent run started after `baseline`, including one an extension started
/// on its own (e.g. with `pi.sendUserMessage()`) while handling the prompt.
async fn agent_run_in_flight(
    client: &PiRpcClient,
    baseline: RunProgress,
) -> Result<bool, ExecutorError> {
    let run_started = || client.progress().agent_starts > baseline.agent_starts;
    if run_started() {
        return Ok(true);
    }
    let state: PiSessionState = client.request(&PiCommand::GetState).await?.into_data()?;
    Ok(state.is_streaming || run_started())
}

async fn run_built_in_command(
    client: &PiRpcClient,
    command: &BuiltInCommand,
) -> Result<(), ExecutorError> {
    let outcome = built_in_command_markdown(client, command).await;
    let (success, markdown) = match outcome {
        Ok(markdown) => (true, markdown),
        Err(message) => (false, message),
    };
    KanbanLogEvent::KanbanCommandResult {
        command: command.name().to_string(),
        success,
        markdown,
    }
    .write(client.log_writer())
    .await;
    Ok(())
}

/// Markdown describing the command's result, or the reason it failed.
async fn built_in_command_markdown(
    client: &PiRpcClient,
    command: &BuiltInCommand,
) -> Result<String, String> {
    match command {
        BuiltInCommand::Compact { instructions } => {
            let result: CompactionResult = request_data(
                client,
                &PiCommand::Compact {
                    custom_instructions: instructions.clone(),
                },
            )
            .await?;
            Ok(format_compaction(&result))
        }
        BuiltInCommand::Session => {
            let stats: SessionStats = request_data(client, &PiCommand::GetSessionStats).await?;
            Ok(format_session_stats(&stats))
        }
        BuiltInCommand::Name { name: None } => Err("Usage: `/name <name>`".to_string()),
        BuiltInCommand::Name { name: Some(name) } => {
            request_data::<serde_json::Value>(
                client,
                &PiCommand::SetSessionName { name: name.clone() },
            )
            .await?;
            Ok(format!("Session renamed to `{name}`"))
        }
        BuiltInCommand::Export { output_path } => {
            let export: ExportResult = request_data(
                client,
                &PiCommand::ExportHtml {
                    output_path: output_path.clone(),
                },
            )
            .await?;
            Ok(format!("Session exported to `{}`", export.path))
        }
    }
}

/// Send `command` and decode the response data, mapping every failure to a readable message.
async fn request_data<T: DeserializeOwned>(
    client: &PiRpcClient,
    command: &PiCommand,
) -> Result<T, String> {
    let response = client
        .request(command)
        .await
        .map_err(|error| error.to_string())?;
    if !response.success {
        return Err(response
            .error
            .unwrap_or_else(|| format!("`{}` failed", response.command)));
    }
    serde_json::from_value(response.data.unwrap_or(serde_json::Value::Null))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::executors::pi::test_support::{FakePi, connect_fake_pi};

    #[test]
    fn built_in_slash_commands_bypass_the_agent() {
        assert_eq!(
            SessionAction::from_prompt(
                "/compact focus on API",
                "/compact focus on API\nextra".to_string()
            ),
            SessionAction::BuiltInCommand(BuiltInCommand::Compact {
                instructions: Some("focus on API".to_string())
            })
        );
    }

    #[test]
    fn everything_else_is_sent_as_the_prompt_with_appended_text() {
        assert_eq!(
            SessionAction::from_prompt("/skill:demo", "/skill:demo\nextra".to_string()),
            SessionAction::Prompt("/skill:demo\nextra".to_string())
        );
        assert_eq!(
            SessionAction::from_prompt("fix the bug", "fix the bug".to_string()),
            SessionAction::Prompt("fix the bug".to_string())
        );
    }

    /// Run `action` against a scripted Pi; the script gets Pi after `get_state` was answered.
    async fn run_scripted(
        action: SessionAction,
        script: impl AsyncFnOnce(&mut FakePi),
    ) -> ExecutorExitResult {
        let (client, mut pi) = connect_fake_pi(CancellationToken::new());
        let (exit_sender, exit_receiver) = oneshot::channel();
        let pi_side = async {
            pi.answer("get_state", json!({"sessionId": "s1"})).await;
            script(&mut pi).await;
            pi.exit_when_stdin_closes().await;
        };
        let session = run_session(client, action, ExitSignalSender::new(exit_sender));
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join(pi_side, session),
        )
        .await
        .expect("the session ends");
        exit_receiver.await.unwrap()
    }

    fn prompt_action() -> SessionAction {
        SessionAction::Prompt("hello".to_string())
    }

    #[tokio::test]
    async fn handled_prompt_without_an_agent_run_finishes_the_session() {
        let result = run_scripted(prompt_action(), async |pi| {
            pi.answer("prompt", json!({"disposition": "handled"})).await;
            pi.answer("get_state", json!({"isStreaming": false})).await;
        })
        .await;
        assert!(matches!(result, ExecutorExitResult::Success));
    }

    #[tokio::test]
    async fn handled_prompt_waits_for_an_agent_run_an_extension_started() {
        let result = run_scripted(prompt_action(), async |pi| {
            pi.answer("prompt", json!({"disposition": "handled"})).await;
            pi.answer("get_state", json!({"isStreaming": true})).await;
            pi.send_record(json!({"type": "agent_start"})).await;
            pi.send_record(json!({"type": "agent_settled", "aborted": false}))
                .await;
        })
        .await;
        assert!(matches!(result, ExecutorExitResult::Success));
    }

    #[tokio::test]
    async fn run_that_settled_before_the_prompt_response_does_not_hang() {
        let result = run_scripted(prompt_action(), async |pi| {
            let command = pi.next_command().await;
            pi.send_record(json!({"type": "agent_start"})).await;
            pi.send_record(json!({"type": "agent_settled", "aborted": false}))
                .await;
            pi.respond_to(&command, json!({"disposition": "started"}))
                .await;
        })
        .await;
        assert!(matches!(result, ExecutorExitResult::Success));
    }

    #[tokio::test]
    async fn pi_exiting_before_the_run_settles_is_a_failure() {
        let result = run_scripted(prompt_action(), async |pi| {
            pi.answer("prompt", json!({"disposition": "started"})).await;
            pi.send_record(json!({"type": "agent_start"})).await;
            pi.exit();
        })
        .await;
        assert!(matches!(result, ExecutorExitResult::Failure));
    }

    #[tokio::test]
    async fn run_ending_in_a_provider_error_is_a_failure() {
        let result = run_scripted(prompt_action(), async |pi| {
            pi.answer("prompt", json!({"disposition": "started"})).await;
            pi.send_record(json!({"type": "agent_start"})).await;
            pi.send_record(json!({
                "type": "message_end",
                "message": {"role": "assistant", "content": [], "stopReason": "error", "errorMessage": "boom"}
            }))
            .await;
            pi.send_record(json!({"type": "agent_settled", "aborted": false}))
                .await;
        })
        .await;
        assert!(matches!(result, ExecutorExitResult::Failure));
    }

    #[tokio::test]
    async fn built_in_command_runs_without_an_agent_turn() {
        let result = run_scripted(
            SessionAction::BuiltInCommand(BuiltInCommand::Session),
            async |pi| {
                pi.answer("get_session_stats", json!({"sessionId": "s1"}))
                    .await;
            },
        )
        .await;
        assert!(matches!(result, ExecutorExitResult::Success));
    }
}
