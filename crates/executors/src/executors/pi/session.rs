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
        CompactionResult, ExportResult, KanbanLogEvent, PiCommand, PromptDisposition, PromptResult,
        SessionStats,
    },
    rpc_client::PiRpcClient,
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
pub async fn run_session(
    client: Arc<PiRpcClient>,
    action: SessionAction,
    exit_signal: ExitSignalSender,
) {
    let exit_result = match perform(&client, action).await {
        Ok(()) if client.latest_run_errored() => ExecutorExitResult::Failure,
        Ok(()) => {
            client.shutdown().await;
            ExecutorExitResult::Success
        }
        Err(error) => {
            tracing::error!("Pi session failed: {error}");
            log_event(
                &client,
                &KanbanLogEvent::KanbanError {
                    message: error.to_string(),
                },
            )
            .await;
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
    let agent_run_started = client.progress().agent_starts > baseline.agent_starts;
    if prompt_result.disposition == PromptDisposition::Handled && !agent_run_started {
        return Ok(());
    }
    client.wait_for_settled(baseline).await;
    Ok(())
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
    log_event(
        client,
        &KanbanLogEvent::KanbanCommandResult {
            command: command.name().to_string(),
            success,
            markdown,
        },
    )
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

async fn log_event(client: &PiRpcClient, event: &KanbanLogEvent) {
    match event.to_log_line() {
        Ok(line) => {
            if let Err(error) = client.log_writer().log_raw(&line).await {
                tracing::warn!("Failed to write Pi log event: {error}");
            }
        }
        Err(error) => tracing::warn!("Failed to serialize Pi log event: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
