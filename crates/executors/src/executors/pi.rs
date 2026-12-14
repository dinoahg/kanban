//! Pi coding agent (`pi --mode rpc`) executor.
//!
//! One `pi --mode rpc` process is started per kanban run with the worktree as
//! its working directory. Follow-ups resume the same Pi session with
//! `--session <id>`. See the submodules for the protocol, the RPC client, log
//! normalization, slash commands and extension dialogs.

pub mod extension_ui;
pub mod models;
pub mod normalize_logs;
pub mod protocol;
pub mod rpc_client;
pub mod session;
pub mod slash_commands;
#[cfg(test)]
mod test_support;
mod tool_actions;

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use async_trait::async_trait;
use derivative::Derivative;
use futures::StreamExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use ts_rs::TS;
use workspace_utils::{
    command_ext::GroupSpawnNoWindowExt, msg_store::MsgStore,
    shell::resolve_executable_path_blocking,
};

pub use self::models::{PiModel, PiThinkingLevel};
use self::{
    extension_ui::ExtensionUiHandler,
    models::model_selector_config,
    rpc_client::PiRpcClient,
    session::{SessionAction, run_session},
    slash_commands::{discover_pi_commands, slash_command_list},
};
use crate::{
    approvals::ExecutorApprovalService,
    command::{CmdOverrides, CommandBuildError, CommandBuilder, apply_overrides},
    env::ExecutionEnv,
    executor_discovery::{ExecutorConfigCacheKey, ExecutorDiscoveredOptions},
    executors::{
        AppendPrompt, AvailabilityInfo, BaseCodingAgent, ExecutorError, SpawnedChild,
        StandardCodingAgentExecutor,
        codex::{client::LogWriter, jsonrpc::ExitSignalSender},
        utils::executor_options_cache,
    },
    logs::utils::patch,
    profile::ExecutorConfig,
    stdout_dup::create_stdout_pipe_writer,
};

const PI_COMMAND: &str = "pi";

fn default_approve_project_resources() -> bool {
    true
}

/// Pi executor configuration.
///
/// ```json
/// {
///   "PI": {
///     "model": "amazon-bedrock/us.anthropic.claude-opus-5-5",
///     "reasoning": "high",
///     "models": [{ "id": "amazon-bedrock/us.anthropic.claude-opus-5-5", "name": "Opus 5.5" }]
///   }
/// }
/// ```
#[derive(Derivative, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[derivative(Debug, PartialEq)]
pub struct Pi {
    #[serde(default)]
    pub append_prompt: AppendPrompt,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        title = "Model",
        description = "Model passed to `pi --model` (e.g. amazon-bedrock/us.anthropic.claude-opus-5-5). Leave empty to use Pi's own default."
    )]
    pub model: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        title = "Reasoning",
        description = "Thinking level passed to `pi --thinking`. Leave empty to use Pi's own default."
    )]
    pub reasoning: Option<PiThinkingLevel>,

    #[serde(default)]
    #[schemars(
        title = "Models",
        description = "Models offered in the model picker. Add any model Pi can use, e.g. one per provider/id."
    )]
    pub models: Vec<PiModel>,

    #[serde(default = "default_approve_project_resources")]
    #[schemars(
        title = "Trust project resources",
        description = "Pass --approve so Pi loads project-local extensions, skills and prompts. Turn off to pass --no-approve."
    )]
    pub approve_project_resources: bool,

    #[serde(flatten)]
    pub cmd: CmdOverrides,

    #[serde(skip)]
    #[ts(skip)]
    #[derivative(Debug = "ignore", PartialEq = "ignore")]
    approvals_service: Option<Arc<dyn ExecutorApprovalService>>,
}

impl Pi {
    fn approval_flag(&self) -> &'static str {
        if self.approve_project_resources {
            "--approve"
        } else {
            "--no-approve"
        }
    }

    /// `pi --mode rpc` plus model, thinking level and project-trust flags.
    fn build_command_builder(&self) -> Result<CommandBuilder, CommandBuildError> {
        let mut builder = CommandBuilder::new(PI_COMMAND)
            .params(["--mode", "rpc"])
            .extend_params([self.approval_flag()]);
        if let Some(model) = &self.model {
            builder = builder.extend_params(["--model", model.as_str()]);
        }
        if let Some(level) = &self.reasoning {
            builder = builder.extend_params(["--thinking", level.as_ref()]);
        }
        apply_overrides(builder, &self.cmd)
    }

    /// A throwaway session that is only used to list commands.
    fn build_discovery_command_builder(&self) -> Result<CommandBuilder, CommandBuildError> {
        let builder = CommandBuilder::new(PI_COMMAND)
            .params(["--mode", "rpc", "--no-session"])
            .extend_params([self.approval_flag()]);
        apply_overrides(builder, &self.cmd)
    }

    /// Everything that changes what discovery returns, so cached options are never stale.
    fn compute_cache_key(&self) -> String {
        serde_json::to_string(&(
            &self.cmd,
            &self.models,
            &self.model,
            self.approve_project_resources,
        ))
        .unwrap_or_default()
    }

    /// Options known without starting Pi: configured models and kanban's built-in commands.
    fn static_discovered_options(&self) -> ExecutorDiscoveredOptions {
        ExecutorDiscoveredOptions {
            model_selector: model_selector_config(self),
            slash_commands: slash_command_list(vec![]),
            ..Default::default()
        }
    }

    async fn spawn_session(
        &self,
        current_dir: &Path,
        prompt: &str,
        resume_session_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let action = SessionAction::from_prompt(prompt, self.append_prompt.combine_prompt(prompt));
        let session_args: Vec<String> = resume_session_id
            .map(|id| vec!["--session".to_string(), id.to_string()])
            .unwrap_or_default();
        let (program_path, args) = self
            .build_command_builder()?
            .build_follow_up(&session_args)?
            .into_resolved()
            .await?;

        let mut command = Command::new(program_path);
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(current_dir)
            .env("NO_COLOR", "1")
            .args(&args);
        env.clone()
            .with_profile(&self.cmd)
            .apply_to_command(&mut command);

        let mut child = command.group_spawn_no_window()?;
        let child_stdout = child
            .inner()
            .stdout
            .take()
            .ok_or_else(|| ExecutorError::Io(std::io::Error::other("Pi missing stdout")))?;
        let child_stdin = child
            .inner()
            .stdin
            .take()
            .ok_or_else(|| ExecutorError::Io(std::io::Error::other("Pi missing stdin")))?;
        let log_pipe = create_stdout_pipe_writer(&mut child)?;

        let (exit_signal_sender, exit_signal) = tokio::sync::oneshot::channel();
        let cancel = CancellationToken::new();
        let approvals = self.approvals_service.clone();
        let cancel_for_session = cancel.clone();
        tokio::spawn(async move {
            let log_writer = LogWriter::new(log_pipe);
            let ui_handler =
                ExtensionUiHandler::new(approvals, log_writer.clone(), cancel_for_session.clone());
            let client = PiRpcClient::start(
                child_stdin,
                child_stdout,
                log_writer,
                ui_handler,
                cancel_for_session,
            );
            run_session(client, action, ExitSignalSender::new(exit_signal_sender)).await;
        });

        Ok(SpawnedChild {
            child,
            exit_signal: Some(exit_signal),
            cancel: Some(cancel),
        })
    }
}

#[async_trait]
impl StandardCodingAgentExecutor for Pi {
    fn apply_overrides(&mut self, executor_config: &ExecutorConfig) {
        if let Some(model_id) = &executor_config.model_id {
            self.model = Some(model_id.clone());
        }
        if let Some(reasoning_id) = &executor_config.reasoning_id {
            self.reasoning = PiThinkingLevel::from_reasoning_id(reasoning_id);
        }
    }

    fn use_approvals(&mut self, approvals: Arc<dyn ExecutorApprovalService>) {
        self.approvals_service = Some(approvals);
    }

    async fn spawn(
        &self,
        current_dir: &Path,
        prompt: &str,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.spawn_session(current_dir, prompt, None, env).await
    }

    async fn spawn_follow_up(
        &self,
        current_dir: &Path,
        prompt: &str,
        session_id: &str,
        reset_to_message_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        if reset_to_message_id.is_some() {
            tracing::warn!(
                "Pi does not support resetting a session to a message; continuing the full session"
            );
        }
        self.spawn_session(current_dir, prompt, Some(session_id), env)
            .await
    }

    fn normalize_logs(
        &self,
        msg_store: Arc<MsgStore>,
        worktree_path: &Path,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        normalize_logs::normalize_logs(msg_store, worktree_path)
    }

    /// Pi manages its own MCP servers (`pi mcp`), so kanban has no config file to edit.
    fn default_mcp_config_path(&self) -> Option<PathBuf> {
        None
    }

    fn get_availability_info(&self) -> AvailabilityInfo {
        let agent_directory_exists = dirs::home_dir()
            .map(|home| home.join(".pi").join("agent").exists())
            .unwrap_or(false);
        if resolve_executable_path_blocking(PI_COMMAND).is_some() || agent_directory_exists {
            AvailabilityInfo::InstallationFound
        } else {
            AvailabilityInfo::NotFound
        }
    }

    fn get_preset_options(&self) -> ExecutorConfig {
        ExecutorConfig {
            executor: BaseCodingAgent::Pi,
            variant: None,
            model_id: self.model.clone(),
            agent_id: None,
            reasoning_id: self.reasoning.map(|level| level.as_ref().to_string()),
            permission_policy: None,
        }
    }

    async fn discover_options(
        &self,
        workdir: Option<&Path>,
        repo_path: Option<&Path>,
    ) -> Result<futures::stream::BoxStream<'static, json_patch::Patch>, ExecutorError> {
        let static_options = self.static_discovered_options();
        let Some(discovery_path) = workdir.or(repo_path).map(Path::to_path_buf) else {
            return Ok(Box::pin(futures::stream::once(async move {
                patch::executor_discovered_options(static_options)
            })));
        };

        let cache = executor_options_cache();
        let cache_key = ExecutorConfigCacheKey::new(
            Some(&discovery_path),
            self.compute_cache_key(),
            BaseCodingAgent::Pi,
        );
        if let Some(cached) = cache.get(&cache_key) {
            return Ok(Box::pin(futures::stream::once(async move {
                patch::executor_discovered_options(cached.as_ref().clone().with_loading(false))
            })));
        }

        let mut loading_options = static_options.clone();
        loading_options.loading_slash_commands = true;
        let initial_patch = patch::executor_discovered_options(loading_options);

        let discovery_command = self.build_discovery_command_builder()?.build_initial()?;
        let cmd_overrides = self.cmd.clone();
        let discovery_stream = async_stream::stream! {
            match discover_pi_commands(discovery_command, &discovery_path, &cmd_overrides).await {
                Ok(pi_commands) => {
                    let mut final_options = static_options;
                    final_options.slash_commands = slash_command_list(pi_commands);
                    yield patch::update_slash_commands(final_options.slash_commands.clone());
                    yield patch::slash_commands_loaded();
                    cache.put(cache_key, final_options);
                }
                Err(error) => {
                    tracing::warn!("Failed to discover Pi commands: {error}");
                    yield patch::discovery_error(error.to_string());
                }
            }
        };

        Ok(Box::pin(
            futures::stream::once(async move { initial_patch }).chain(discovery_stream),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_selector::PermissionPolicy;

    fn pi_from_json(value: serde_json::Value) -> Pi {
        serde_json::from_value(value).expect("valid Pi configuration")
    }

    fn command_args(pi: &Pi) -> Vec<String> {
        let parts = pi
            .build_command_builder()
            .unwrap()
            .build_follow_up(&[])
            .unwrap();
        let (program, args) = parts.into_parts();
        std::iter::once(program).chain(args).collect()
    }

    #[test]
    fn minimal_configuration_trusts_project_resources_and_has_no_models() {
        let pi = pi_from_json(serde_json::json!({}));
        assert!(pi.approve_project_resources);
        assert!(pi.models.is_empty());
        assert_eq!(command_args(&pi), ["pi", "--mode", "rpc", "--approve"]);
    }

    #[test]
    fn model_thinking_and_trust_flags_are_passed_to_pi() {
        let pi = pi_from_json(serde_json::json!({
            "model": "amazon-bedrock/us.anthropic.claude-opus-5-5",
            "reasoning": "xhigh",
            "approve_project_resources": false,
            "additional_params": ["--offline"]
        }));
        assert_eq!(
            command_args(&pi),
            [
                "pi",
                "--mode",
                "rpc",
                "--no-approve",
                "--model",
                "amazon-bedrock/us.anthropic.claude-opus-5-5",
                "--thinking",
                "xhigh",
                "--offline"
            ]
        );
    }

    #[test]
    fn discovery_uses_a_throwaway_session() {
        let pi = pi_from_json(serde_json::json!({"model": "a/b", "reasoning": "high"}));
        let (program, args) = pi
            .build_discovery_command_builder()
            .unwrap()
            .build_initial()
            .unwrap()
            .into_parts();
        assert_eq!(program, "pi");
        assert_eq!(args, ["--mode", "rpc", "--no-session", "--approve"]);
    }

    #[test]
    fn follow_up_resumes_the_pi_session() {
        let pi = pi_from_json(serde_json::json!({}));
        let (_, args) = pi
            .build_command_builder()
            .unwrap()
            .build_follow_up(&["--session".to_string(), "abc".to_string()])
            .unwrap()
            .into_parts();
        assert_eq!(args, ["--mode", "rpc", "--approve", "--session", "abc"]);
    }

    #[test]
    fn overrides_select_model_and_reasoning() {
        let mut pi = pi_from_json(serde_json::json!({"model": "a/one", "reasoning": "low"}));
        let mut config = ExecutorConfig::new(BaseCodingAgent::Pi);
        config.model_id = Some("a/two".to_string());
        config.reasoning_id = Some("max".to_string());
        config.permission_policy = Some(PermissionPolicy::Supervised);
        pi.apply_overrides(&config);
        assert_eq!(pi.model.as_deref(), Some("a/two"));
        assert_eq!(pi.reasoning, Some(PiThinkingLevel::Max));

        config.reasoning_id = Some("default".to_string());
        pi.apply_overrides(&config);
        assert_eq!(
            pi.reasoning, None,
            "the Default option passes no --thinking"
        );
    }

    #[test]
    fn preset_options_report_model_and_reasoning_without_permissions() {
        let pi = pi_from_json(serde_json::json!({"model": "a/one", "reasoning": "xhigh"}));
        let options = pi.get_preset_options();
        assert_eq!(options.executor, BaseCodingAgent::Pi);
        assert_eq!(options.model_id.as_deref(), Some("a/one"));
        assert_eq!(options.reasoning_id.as_deref(), Some("xhigh"));
        assert_eq!(options.permission_policy, None);
    }

    #[tokio::test]
    async fn model_selector_offers_exactly_the_configured_models_with_reasoning_options() {
        let pi = pi_from_json(serde_json::json!({
            "model": "amazon-bedrock/us.anthropic.claude-opus-5-5",
            "models": [
                {"id": "amazon-bedrock/us.anthropic.claude-opus-5-5", "name": "Opus 5.5"},
                {"id": "openai/gpt-5", "name": "GPT-5"}
            ]
        }));
        let options = pi.static_discovered_options();
        let model_ids: Vec<&str> = options
            .model_selector
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(
            model_ids,
            [
                "amazon-bedrock/us.anthropic.claude-opus-5-5",
                "openai/gpt-5"
            ]
        );
        assert_eq!(options.model_selector.models[1].name, "GPT-5");
        for model in &options.model_selector.models {
            assert_eq!(model.reasoning_options.len(), 8);
            assert!(model.reasoning_options[0].is_default);
        }
        assert_eq!(
            options.model_selector.default_model.as_deref(),
            Some("amazon-bedrock/us.anthropic.claude-opus-5-5")
        );
        assert!(options.model_selector.permissions.is_empty());
        assert!(
            options
                .slash_commands
                .iter()
                .any(|command| command.name == "compact")
        );

        // Without a directory to discover in, only the static options are returned.
        let mut stream = pi.discover_options(None, None).await.unwrap();
        assert!(stream.next().await.is_some());
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn pi_has_no_mcp_config_and_no_extra_capabilities() {
        let pi = pi_from_json(serde_json::json!({}));
        assert_eq!(pi.default_mcp_config_path(), None);
        let agent = crate::executors::CodingAgent::Pi(pi);
        assert!(!agent.supports_mcp());
        assert_eq!(
            agent.capabilities(),
            vec![crate::executors::BaseAgentCapability::ContextUsage]
        );
    }
}
