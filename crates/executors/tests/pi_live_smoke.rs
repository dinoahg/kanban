//! Live smoke test for the Pi executor against the real `pi` CLI.
//!
//! Ignored by default because it needs an installed and authenticated `pi`
//! and makes real model calls:
//!
//! ```text
//! PI_SMOKE_MODEL=amazon-bedrock/us.anthropic.claude-sonnet-4-5-20250929-v1:0 \
//!   cargo test -p executors --test pi_live_smoke -- --ignored --nocapture
//! ```

use std::{
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use executors::{
    approvals::{ExecutorApprovalError, ExecutorApprovalService},
    env::{ExecutionEnv, RepoContext},
    executors::{SpawnedChild, StandardCodingAgentExecutor, pi::Pi},
    logs::{
        ActionType, NormalizedEntry, NormalizedEntryType,
        utils::patch::extract_normalized_entry_from_patch,
    },
    profile::ExecutorConfig,
};
use futures::StreamExt;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;
use workspace_utils::{
    approvals::{ApprovalStatus, QuestionAnswer, QuestionStatus},
    log_msg::LogMsg,
    msg_store::MsgStore,
};

struct RunOutcome {
    entries: Vec<NormalizedEntry>,
    session_id: Option<String>,
    succeeded: bool,
}

impl RunOutcome {
    fn text(&self) -> String {
        self.entries
            .iter()
            .map(|entry| entry.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn assistant_text(&self) -> String {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.entry_type, NormalizedEntryType::AssistantMessage))
            .map(|entry| entry.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn smoke_model() -> String {
    std::env::var("PI_SMOKE_MODEL").unwrap_or_else(|_| {
        "amazon-bedrock/us.anthropic.claude-sonnet-4-5-20250929-v1:0".to_string()
    })
}

fn pi_with(reasoning: Option<&str>) -> Pi {
    let mut configuration = serde_json::json!({"model": smoke_model()});
    if let Some(level) = reasoning {
        configuration["reasoning"] = level.into();
    }
    serde_json::from_value(configuration).expect("valid Pi configuration")
}

fn scratch_repository() -> std::path::PathBuf {
    let directory = std::env::temp_dir().join(format!("pi-smoke-{}", uuid::Uuid::new_v4()));
    let skill_directory = directory.join(".pi/skills/demo");
    std::fs::create_dir_all(&skill_directory).unwrap();
    std::fs::write(
        skill_directory.join("SKILL.md"),
        "---\nname: demo\ndescription: Demo skill that says DEMO-OK\n---\nWhen invoked, reply with exactly DEMO-OK.\n",
    )
    .unwrap();
    std::fs::write(directory.join("a.txt"), "hello\n").unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&directory)
        .status()
        .unwrap();
    assert!(status.success());
    directory
}

/// Name of any skill directory below `~/.pi/agent/skills`.
fn first_global_skill_name() -> Option<String> {
    let skills_directory = dirs::home_dir()?.join(".pi/agent/skills");
    std::fs::read_dir(skills_directory)
        .ok()?
        .flatten()
        .find(|entry| entry.path().join("SKILL.md").is_file())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
}

async fn forward_lines(
    reader: impl tokio::io::AsyncRead + Unpin,
    store: Arc<MsgStore>,
    to_stderr: bool,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = format!("{line}\n");
        if to_stderr {
            store.push(LogMsg::Stderr(line));
        } else {
            store.push_stdout(line);
        }
    }
}

/// Run a spawned Pi process the way the container does and collect the normalized conversation.
async fn collect(
    mut spawned: SpawnedChild,
    pi: &Pi,
    directory: &Path,
    prompt_summary: &str,
) -> RunOutcome {
    let store = Arc::new(MsgStore::new());
    let normalizers = pi.normalize_logs(store.clone(), directory);
    let stdout = spawned.child.inner().stdout.take().unwrap();
    let stderr = spawned.child.inner().stderr.take().unwrap();
    let readers = [
        tokio::spawn(forward_lines(stdout, store.clone(), false)),
        tokio::spawn(forward_lines(stderr, store.clone(), true)),
    ];

    let mut exit_signal = spawned.exit_signal.take().unwrap();
    let succeeded;
    tokio::select! {
        result = &mut exit_signal => {
            succeeded = matches!(result, Ok(executors::executors::ExecutorExitResult::Success));
            let _ = spawned.child.kill().await;
        }
        status = spawned.child.wait() => {
            succeeded = status.map(|status| status.success()).unwrap_or(false);
        }
    }
    for reader in readers {
        let _ = reader.await;
    }
    store.push_finished();
    for normalizer in normalizers {
        let _ = normalizer.await;
    }

    let mut entries: Vec<Option<NormalizedEntry>> = Vec::new();
    let mut session_id = None;
    for message in store.get_history() {
        match message {
            LogMsg::SessionId(id) => session_id = Some(id),
            LogMsg::JsonPatch(patch) => {
                if let Some((index, entry)) = extract_normalized_entry_from_patch(&patch) {
                    if entries.len() <= index {
                        entries.resize(index + 1, None);
                    }
                    entries[index] = Some(entry);
                }
            }
            _ => {}
        }
    }
    let outcome = RunOutcome {
        entries: entries.into_iter().flatten().collect(),
        session_id,
        succeeded,
    };
    println!(
        "--- {prompt_summary} (succeeded: {})\n{}",
        outcome.succeeded,
        outcome
            .entries
            .iter()
            .map(|entry| format!(
                "[{:?}] {}",
                entry.entry_type,
                entry.content.lines().next().unwrap_or_default()
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
    outcome
}

fn environment() -> ExecutionEnv {
    ExecutionEnv::new(RepoContext::default(), false, String::new())
}

async fn first_turn(pi: &Pi, directory: &Path, prompt: &str) -> RunOutcome {
    let spawned = pi.spawn(directory, prompt, &environment()).await.unwrap();
    collect(spawned, pi, directory, prompt).await
}

async fn follow_up(pi: &Pi, directory: &Path, prompt: &str, session_id: &str) -> RunOutcome {
    let spawned = pi
        .spawn_follow_up(directory, prompt, session_id, None, &environment())
        .await
        .unwrap();
    collect(spawned, pi, directory, prompt).await
}

#[tokio::test]
#[ignore = "needs an authenticated `pi` and makes real model calls"]
async fn pi_executor_end_to_end() {
    let directory = scratch_repository();

    // Plain prompt with a tool call.
    let pi = pi_with(None);
    let first = first_turn(
        &pi,
        &directory,
        "Use the bash tool to run `cat a.txt`, then answer with the file content only.",
    )
    .await;
    assert!(first.succeeded, "first run failed:\n{}", first.text());
    assert!(first.entries.iter().any(|entry| matches!(
        &entry.entry_type,
        NormalizedEntryType::ToolUse {
            action_type: ActionType::CommandRun { .. },
            ..
        }
    )));
    assert!(first.assistant_text().to_lowercase().contains("hello"));
    let session_id = first.session_id.clone().expect("session id reported");

    // Follow-up resumes the same Pi session.
    let second = follow_up(
        &pi,
        &directory,
        "What did the file contain? Answer with one word.",
        &session_id,
    )
    .await;
    assert!(second.succeeded, "follow-up failed:\n{}", second.text());
    assert!(second.assistant_text().to_lowercase().contains("hello"));
    assert_eq!(second.session_id.as_deref(), Some(session_id.as_str()));

    // The skill is listed and expands when used as a slash command.
    let mut stream = pi.discover_options(Some(&directory), None).await.unwrap();
    let mut patches = Vec::new();
    while let Some(patch) = stream.next().await {
        patches.push(serde_json::to_string(&patch).unwrap());
    }
    let discovery = patches.join("\n");
    assert!(
        discovery.contains("skill:demo"),
        "skill not listed:\n{discovery}"
    );
    for built_in in ["compact", "session", "name", "export"] {
        assert!(
            discovery.contains(&format!(r#""name":"{built_in}""#)),
            "{built_in} not listed:\n{discovery}"
        );
    }
    let global_skill = first_global_skill_name().expect("a skill in ~/.pi/agent/skills");
    assert!(
        discovery.contains(&format!("skill:{global_skill}")),
        "global skill {global_skill} not listed:\n{discovery}"
    );
    let skill = follow_up(&pi, &directory, "/skill:demo", &session_id).await;
    assert!(skill.succeeded);
    assert!(
        skill.assistant_text().contains("DEMO-OK"),
        "{}",
        skill.text()
    );

    // Kanban-handled commands.
    let session = follow_up(&pi, &directory, "/session", &session_id).await;
    assert!(session.succeeded);
    assert!(session.text().contains(&session_id), "{}", session.text());
    let name = follow_up(&pi, &directory, "/name smoke-test", &session_id).await;
    assert!(name.text().contains("smoke-test"), "{}", name.text());
    let compact = follow_up(&pi, &directory, "/compact", &session_id).await;
    assert!(compact.succeeded);
    assert!(
        compact.text().to_lowercase().contains("compact"),
        "{}",
        compact.text()
    );

    // Model and reasoning switch through the executor configuration.
    let mut switched = pi_with(None);
    switched.apply_overrides(&{
        let mut config = ExecutorConfig::new(executors::executors::BaseCodingAgent::Pi);
        config.model_id = Some(smoke_model());
        config.reasoning_id = Some("low".to_string());
        config
    });
    let after_switch = follow_up(&switched, &directory, "Say OK.", &session_id).await;
    assert!(after_switch.succeeded, "{}", after_switch.text());
    assert!(!after_switch.assistant_text().is_empty());

    let _ = std::fs::remove_dir_all(&directory);
}

/// Answers every question with the next canned answer, like a user clicking through the banner.
struct CannedAnswers {
    answers: Vec<&'static str>,
    next_answer: AtomicUsize,
}

#[async_trait]
impl ExecutorApprovalService for CannedAnswers {
    async fn create_tool_approval(
        &self,
        _tool_name: &str,
    ) -> Result<String, ExecutorApprovalError> {
        Ok("tool".to_string())
    }

    async fn create_question_approval(
        &self,
        _tool_name: &str,
        _question_count: usize,
    ) -> Result<String, ExecutorApprovalError> {
        Ok("question".to_string())
    }

    async fn wait_tool_approval(
        &self,
        _approval_id: &str,
        _cancel: CancellationToken,
    ) -> Result<ApprovalStatus, ExecutorApprovalError> {
        Ok(ApprovalStatus::Approved)
    }

    async fn wait_question_answer(
        &self,
        _approval_id: &str,
        _cancel: CancellationToken,
    ) -> Result<QuestionStatus, ExecutorApprovalError> {
        let index = self.next_answer.fetch_add(1, Ordering::SeqCst);
        Ok(QuestionStatus::Answered {
            answers: vec![QuestionAnswer {
                question: String::new(),
                answer: vec![self.answers[index].to_string()],
            }],
        })
    }
}

#[tokio::test]
#[ignore = "needs an authenticated `pi`"]
async fn extension_dialogs_are_answered_through_the_question_flow() {
    let directory = scratch_repository();
    let extension = directory.join("ask.ts");
    std::fs::write(
        &extension,
        r#"export default function (pi) {
  pi.registerCommand("askme", {
    description: "ask the user things",
    handler: async (args, ctx) => {
      const choice = await ctx.ui.select("Pick one", ["Alpha", "Beta"]);
      const ok = await ctx.ui.confirm("Sure?", "Really sure about " + choice);
      const text = await ctx.ui.input("Your name", "type here");
      ctx.ui.notify("got " + JSON.stringify({choice, ok, text}), "info");
    },
  });
}
"#,
    )
    .unwrap();

    let mut pi: Pi = serde_json::from_value(serde_json::json!({
        "model": smoke_model(),
        "additional_params": ["-e", extension.to_string_lossy()],
    }))
    .unwrap();
    pi.use_approvals(Arc::new(CannedAnswers {
        answers: vec!["Beta", "Yes", "Bob"],
        next_answer: AtomicUsize::new(0),
    }));

    let outcome = first_turn(&pi, &directory, "/askme").await;
    assert!(outcome.succeeded, "{}", outcome.text());
    assert!(
        outcome
            .text()
            .contains(r#"got {"choice":"Beta","ok":true,"text":"Bob"}"#),
        "{}",
        outcome.text()
    );
    let questions = outcome
        .entries
        .iter()
        .filter(|entry| {
            matches!(
                &entry.entry_type,
                NormalizedEntryType::ToolUse {
                    action_type: ActionType::AskUserQuestion { .. },
                    ..
                }
            )
        })
        .count();
    assert_eq!(questions, 3);

    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
#[ignore = "needs an authenticated `pi` and makes real model calls"]
async fn cancelling_aborts_the_active_run_and_lets_pi_exit() {
    let directory = scratch_repository();
    let pi = pi_with(None);
    let spawned = pi
        .spawn(
            &directory,
            "Use the bash tool to run `sleep 60`, then say done.",
            &environment(),
        )
        .await
        .unwrap();
    let cancel = spawned.cancel.clone().expect("cancellation token");
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(12)).await;
        cancel.cancel();
    });

    let started = std::time::Instant::now();
    let outcome = collect(spawned, &pi, &directory, "cancelled run").await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(40),
        "the run was not aborted"
    );
    assert!(outcome.text().contains("Run aborted"), "{}", outcome.text());

    let _ = std::fs::remove_dir_all(&directory);
}
