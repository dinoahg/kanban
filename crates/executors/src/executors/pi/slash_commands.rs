//! Slash commands for Pi: discovery plus the commands kanban handles itself.
//!
//! Pi's RPC `get_commands` lists extension commands, prompt templates and
//! skills; those are sent to Pi as ordinary prompt text and Pi expands them.
//! Pi's interactive built-ins are not available over RPC, so kanban offers a
//! small set itself (`/compact`, `/session`, `/name`, `/export`) and runs them
//! as quick RPC commands without starting an agent turn.

use std::{path::Path, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};
use workspace_utils::command_ext::GroupSpawnNoWindowExt;

use super::protocol::{
    CompactionResult, PiCommand, PiCommandInfo, PiCommandList, PiOutput, RpcRequest, SessionStats,
};
use crate::{
    command::{CmdOverrides, CommandParts},
    env::{ExecutionEnv, RepoContext},
    executors::{
        ExecutorError, SlashCommandDescription,
        utils::{SlashCommandCall, parse_slash_command},
    },
};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);
const DISCOVERY_REQUEST_ID: &str = "discover-commands";

/// A slash command that kanban runs itself through Pi's RPC API.
///
/// ```ignore
/// assert_eq!(
///     BuiltInCommand::parse("/name my feature"),
///     Some(BuiltInCommand::Name { name: Some("my feature".into()) }),
/// );
/// assert_eq!(BuiltInCommand::parse("/skill:review"), None);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltInCommand {
    Compact { instructions: Option<String> },
    Session,
    Name { name: Option<String> },
    Export { output_path: Option<String> },
}

impl BuiltInCommand {
    pub fn parse(prompt: &str) -> Option<Self> {
        let call: SlashCommandCall<'_> = parse_slash_command(prompt)?;
        let argument = (!call.arguments.is_empty()).then(|| call.arguments.to_string());
        match call.name.as_str() {
            "compact" => Some(Self::Compact {
                instructions: argument,
            }),
            "session" => Some(Self::Session),
            "name" => Some(Self::Name { name: argument }),
            "export" => Some(Self::Export {
                output_path: argument,
            }),
            _ => None,
        }
    }

    /// Command name without the slash, as shown in logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Compact { .. } => "compact",
            Self::Session => "session",
            Self::Name { .. } => "name",
            Self::Export { .. } => "export",
        }
    }
}

fn built_in_command_descriptions() -> Vec<SlashCommandDescription> {
    [
        (
            "compact",
            "Summarize the conversation to free up context. Optional: /compact [instructions]",
        ),
        (
            "session",
            "Show session id, message counts, tokens, cost and context usage",
        ),
        ("name", "Set the session display name: /name <name>"),
        (
            "export",
            "Export the session to an HTML file. Optional: /export [path]",
        ),
    ]
    .map(|(name, description)| SlashCommandDescription {
        name: name.to_string(),
        description: Some(description.to_string()),
    })
    .to_vec()
}

/// The kanban built-ins followed by the commands Pi reported.
/// Pi commands that collide with a built-in are dropped because the built-in wins at spawn time.
pub fn slash_command_list(pi_commands: Vec<PiCommandInfo>) -> Vec<SlashCommandDescription> {
    let mut commands = built_in_command_descriptions();
    for pi_command in pi_commands {
        if commands.iter().any(|known| known.name == pi_command.name) {
            continue;
        }
        commands.push(SlashCommandDescription {
            name: pi_command.name,
            description: pi_command.description,
        });
    }
    commands
}

/// Start a short-lived `pi --mode rpc --no-session` in `workdir` and ask it for its commands.
pub async fn discover_pi_commands(
    command_parts: CommandParts,
    workdir: &Path,
    cmd_overrides: &CmdOverrides,
) -> Result<Vec<PiCommandInfo>, ExecutorError> {
    let (program_path, args) = command_parts.into_resolved().await?;
    let mut command = Command::new(program_path);
    command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .current_dir(workdir)
        .args(args);
    ExecutionEnv::new(RepoContext::default(), false, String::new())
        .with_profile(cmd_overrides)
        .apply_to_command(&mut command);

    let mut child = command.group_spawn_no_window()?;
    let stdin = child
        .inner()
        .stdin
        .take()
        .ok_or_else(|| ExecutorError::Io(std::io::Error::other("Pi missing stdin")))?;
    let stdout = child
        .inner()
        .stdout
        .take()
        .ok_or_else(|| ExecutorError::Io(std::io::Error::other("Pi missing stdout")))?;

    let discovery = request_commands(stdin, stdout);
    let result = tokio::time::timeout(DISCOVERY_TIMEOUT, discovery).await;
    let _ = child.kill().await;
    result.map_err(|_| {
        ExecutorError::Io(std::io::Error::other("Timed out discovering Pi commands"))
    })?
}

async fn request_commands(
    mut stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
) -> Result<Vec<PiCommandInfo>, ExecutorError> {
    let mut request = serde_json::to_string(&RpcRequest {
        id: Some(DISCOVERY_REQUEST_ID.to_string()),
        command: &PiCommand::GetCommands,
    })?;
    request.push('\n');
    stdin.write_all(request.as_bytes()).await?;
    stdin.flush().await?;

    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).await? == 0 {
            return Err(ExecutorError::Io(std::io::Error::other(
                "Pi exited before listing its commands",
            )));
        }
        if let Ok(PiOutput::Response(response)) = serde_json::from_slice::<PiOutput>(&line)
            && response.id.as_deref() == Some(DISCOVERY_REQUEST_ID)
        {
            let list: PiCommandList = response.into_data()?;
            return Ok(list.commands);
        }
    }
}

/// Markdown shown after `/compact`.
pub fn format_compaction(result: &CompactionResult) -> String {
    let mut text = match (result.tokens_before, result.estimated_tokens_after) {
        (Some(before), Some(after)) => {
            format!("**Context compacted:** {before} → ~{after} tokens")
        }
        _ => "**Context compacted**".to_string(),
    };
    if !result.summary.trim().is_empty() {
        text.push_str("\n\n");
        text.push_str(result.summary.trim());
    }
    text
}

/// Markdown shown after `/session`.
pub fn format_session_stats(stats: &SessionStats) -> String {
    let mut lines = vec![format!(
        "**Session** `{}`",
        stats.session_id.as_deref().unwrap_or("unknown")
    )];
    if let Some(file) = &stats.session_file {
        lines.push(format!("- File: `{file}`"));
    }
    lines.push(format!(
        "- Messages: {} user, {} assistant, {} tool calls",
        stats.user_messages, stats.assistant_messages, stats.tool_calls
    ));
    lines.push(format!(
        "- Tokens: {} total ({} input, {} output, {} cache read, {} cache write)",
        stats.tokens.total,
        stats.tokens.input,
        stats.tokens.output,
        stats.tokens.cache_read,
        stats.tokens.cache_write
    ));
    lines.push(format!("- Cost: ${:.4}", stats.cost));
    if let Some(usage) = &stats.context_usage
        && let (Some(tokens), Some(window)) = (usage.tokens, usage.context_window)
    {
        let percent = usage
            .percent
            .map(|percent| format!(" ({percent:.1}%)"))
            .unwrap_or_default();
        lines.push(format!("- Context: {tokens} / {window} tokens{percent}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_built_in_commands_with_arguments() {
        assert_eq!(
            BuiltInCommand::parse("/compact keep the API decisions"),
            Some(BuiltInCommand::Compact {
                instructions: Some("keep the API decisions".to_string())
            })
        );
        assert_eq!(
            BuiltInCommand::parse("  /compact"),
            Some(BuiltInCommand::Compact { instructions: None })
        );
        assert_eq!(
            BuiltInCommand::parse("/session"),
            Some(BuiltInCommand::Session)
        );
        assert_eq!(
            BuiltInCommand::parse("/name My Feature"),
            Some(BuiltInCommand::Name {
                name: Some("My Feature".to_string())
            })
        );
        assert_eq!(
            BuiltInCommand::parse("/export /tmp/out.html"),
            Some(BuiltInCommand::Export {
                output_path: Some("/tmp/out.html".to_string())
            })
        );
        assert_eq!(
            BuiltInCommand::parse("/export"),
            Some(BuiltInCommand::Export { output_path: None })
        );
    }

    #[test]
    fn other_prompts_are_left_for_pi_to_expand() {
        for prompt in [
            "/skill:demo",
            "/fix-tests now",
            "plain text",
            "/",
            "/new",
            "/model",
        ] {
            assert_eq!(BuiltInCommand::parse(prompt), None, "{prompt}");
        }
    }

    // Captured from `get_commands` of pi 1.7.0 (sourceInfo trimmed).
    #[test]
    fn maps_pi_command_list_after_the_built_ins() {
        let response = json!({
            "type": "response", "command": "get_commands", "success": true,
            "data": {"commands": [
                {"name": "websearch", "description": "Open web search curator", "source": "extension",
                 "sourceInfo": {"path": "/x/index.js", "source": "npm:pi-web-access", "scope": "user", "origin": "package"}},
                {"name": "skill:demo", "description": "Demo skill that says DEMO-OK", "source": "skill",
                 "sourceInfo": {"path": "/tmp/pi-probe/.pi/skills/demo/SKILL.md", "source": "local", "scope": "project", "origin": "top-level"}},
                {"name": "compact", "source": "extension"},
                {"name": "no-description", "source": "prompt"}
            ]}
        });
        let PiOutput::Response(response) = serde_json::from_value(response).unwrap() else {
            panic!("expected response");
        };
        let list: PiCommandList = response.into_data().unwrap();
        let commands = slash_command_list(list.commands);

        let names: Vec<&str> = commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "compact",
                "session",
                "name",
                "export",
                "websearch",
                "skill:demo",
                "no-description"
            ]
        );
        assert_eq!(
            commands[5].description.as_deref(),
            Some("Demo skill that says DEMO-OK")
        );
        assert_eq!(commands[6].description, None);
        // The built-in /compact keeps kanban's description, not the extension's.
        assert!(
            commands[0]
                .description
                .as_deref()
                .unwrap()
                .starts_with("Summarize")
        );
    }

    #[test]
    fn formats_compaction_result() {
        let result: CompactionResult = serde_json::from_value(json!({
            "summary": "Worked on X.",
            "firstKeptEntryId": "abc",
            "tokensBefore": 150000,
            "estimatedTokensAfter": 32000
        }))
        .unwrap();
        assert_eq!(
            format_compaction(&result),
            "**Context compacted:** 150000 → ~32000 tokens\n\nWorked on X."
        );
    }

    // Captured from `get_session_stats` of pi 1.7.0.
    #[test]
    fn formats_session_stats() {
        let stats: SessionStats = serde_json::from_value(json!({
            "sessionFile": "/Users/ndo/.pi/agent/sessions/s.jsonl",
            "sessionId": "01a272ba-3b84-7166-b8de-5d9d0e7ff8cd",
            "userMessages": 1, "assistantMessages": 1, "toolCalls": 0, "toolResults": 0, "totalMessages": 3,
            "tokens": {"input": 10, "output": 124, "cacheRead": 9046, "cacheWrite": 555, "total": 9735},
            "cost": 0.0073535549999999995,
            "contextUsage": {"tokens": 9735, "contextWindow": 200000, "percent": 4.8675}
        }))
        .unwrap();
        assert_eq!(
            format_session_stats(&stats),
            "**Session** `01a272ba-3b84-7166-b8de-5d9d0e7ff8cd`\n\
             - File: `/Users/ndo/.pi/agent/sessions/s.jsonl`\n\
             - Messages: 1 user, 1 assistant, 0 tool calls\n\
             - Tokens: 9735 total (10 input, 124 output, 9046 cache read, 555 cache write)\n\
             - Cost: $0.0074\n\
             - Context: 9735 / 200000 tokens (4.9%)"
        );
    }

    #[test]
    fn session_stats_without_context_usage_omit_the_context_line() {
        let stats: SessionStats = serde_json::from_value(json!({"sessionId": "abc"})).unwrap();
        assert!(!format_session_stats(&stats).contains("Context:"));
    }
}
