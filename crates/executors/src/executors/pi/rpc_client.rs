//! Bidirectional client for one `pi --mode rpc` process.
//!
//! A background reader task consumes Pi's stdout (split on LF only, as the RPC
//! framing requires). Every record the normalizer needs is forwarded to the
//! log stream; responses are routed to their waiting request, dialog requests
//! are answered through the [`ExtensionUiHandler`], and run progress
//! (`agent_start` / `agent_settled`) is published through a watch channel.
//!
//! ```ignore
//! let client = PiRpcClient::start(stdin, stdout, log_writer, ui_handler, cancel);
//! let baseline = client.progress();
//! client.request(&PiCommand::Prompt { message }).await?;
//! client.wait_for_settled(baseline).await;
//! ```

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    sync::{Mutex, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

use super::{
    extension_ui::ExtensionUiHandler,
    protocol::{
        AssistantMessage, PiCommand, PiMessage, PiOutput, RpcRequest, RpcResponse, StopReason,
    },
};
use crate::executors::{ExecutorError, codex::client::LogWriter};

/// How long to wait for Pi to exit after its stdin was closed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Counters describing the runs Pi has started and finished so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunProgress {
    pub agent_starts: u64,
    pub settled_runs: u64,
    /// Pi's stdout ended, so no further progress will happen.
    pub output_closed: bool,
}

type PendingResponses = StdMutex<HashMap<String, oneshot::Sender<RpcResponse>>>;

pub struct PiRpcClient {
    stdin: Mutex<Option<ChildStdin>>,
    pending_responses: PendingResponses,
    next_request_id: AtomicU64,
    progress: watch::Sender<RunProgress>,
    log_writer: LogWriter,
    ui_handler: ExtensionUiHandler,
    /// True while the latest assistant message of the current run ended in an error.
    latest_run_errored: AtomicBool,
}

impl PiRpcClient {
    /// Take over Pi's pipes and start reading its output.
    ///
    /// When `cancel` fires, Pi is asked to `abort` the active run; the run then
    /// settles normally.
    pub fn start(
        stdin: ChildStdin,
        stdout: ChildStdout,
        log_writer: LogWriter,
        ui_handler: ExtensionUiHandler,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        let client = Arc::new(Self {
            stdin: Mutex::new(Some(stdin)),
            pending_responses: StdMutex::new(HashMap::new()),
            next_request_id: AtomicU64::new(1),
            progress: watch::channel(RunProgress::default()).0,
            log_writer,
            ui_handler,
            latest_run_errored: AtomicBool::new(false),
        });
        tokio::spawn(Arc::clone(&client).read_output(stdout, cancel));
        client
    }

    pub fn progress(&self) -> RunProgress {
        *self.progress.borrow()
    }

    /// Whether the latest run ended with a provider error (so the process should be marked failed).
    pub fn latest_run_errored(&self) -> bool {
        self.latest_run_errored.load(Ordering::SeqCst)
    }

    pub fn log_writer(&self) -> &LogWriter {
        &self.log_writer
    }

    /// Send a command and wait for its response.
    pub async fn request(&self, command: &PiCommand) -> Result<RpcResponse, ExecutorError> {
        let request_id = self
            .next_request_id
            .fetch_add(1, Ordering::SeqCst)
            .to_string();
        let (response_sender, response_receiver) = oneshot::channel();
        self.pending_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(request_id.clone(), response_sender);
        self.write_command(Some(request_id), command).await?;
        response_receiver.await.map_err(|_| {
            ExecutorError::Io(std::io::Error::other(
                "Pi exited before answering the command",
            ))
        })
    }

    /// Send a command that has no response to wait for (dialog answers, abort).
    pub async fn send(&self, command: &PiCommand) -> Result<(), ExecutorError> {
        self.write_command(None, command).await
    }

    /// Wait until a run started after `baseline` has settled, or Pi's output ended.
    pub async fn wait_for_settled(&self, baseline: RunProgress) {
        let mut progress = self.progress.subscribe();
        let _ = progress
            .wait_for(|current| {
                current.settled_runs > baseline.settled_runs || current.output_closed
            })
            .await;
    }

    /// Close Pi's stdin (its request for an orderly shutdown) and wait for it to finish.
    pub async fn shutdown(&self) {
        self.stdin.lock().await.take();
        let mut progress = self.progress.subscribe();
        let _ = tokio::time::timeout(
            SHUTDOWN_GRACE,
            progress.wait_for(|current| current.output_closed),
        )
        .await;
    }

    async fn write_command(
        &self,
        request_id: Option<String>,
        command: &PiCommand,
    ) -> Result<(), ExecutorError> {
        let mut line = serde_json::to_string(&RpcRequest {
            id: request_id,
            command,
        })?;
        line.push('\n');
        let mut stdin_guard = self.stdin.lock().await;
        let stdin = stdin_guard.as_mut().ok_or_else(|| {
            ExecutorError::Io(std::io::Error::other("Pi stdin is already closed"))
        })?;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn read_output(self: Arc<Self>, stdout: ChildStdout, cancel: CancellationToken) {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut abort_sent = false;
        loop {
            line.clear();
            tokio::select! {
                biased;
                _ = cancel.cancelled(), if !abort_sent => {
                    abort_sent = true;
                    if let Err(error) = self.send(&PiCommand::Abort).await {
                        tracing::warn!("Failed to send abort to Pi: {error}");
                    }
                }
                read_result = reader.read_until(b'\n', &mut line) => match read_result {
                    Ok(0) => break,
                    Ok(_) => self.handle_line(&line).await,
                    Err(error) => {
                        tracing::error!("Error reading Pi stdout: {error}");
                        break;
                    }
                },
            }
        }
        // Dropping the senders fails requests that can no longer be answered.
        self.pending_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.progress
            .send_modify(|progress| progress.output_closed = true);
    }

    async fn handle_line(self: &Arc<Self>, raw_line: &[u8]) {
        let text = String::from_utf8_lossy(raw_line);
        let text = text.trim_end_matches(['\n', '\r']);
        if text.is_empty() {
            return;
        }
        let output = match serde_json::from_str::<PiOutput>(text) {
            Ok(output) => output,
            Err(error) => {
                // Not a protocol record (e.g. a stray startup line): keep it visible in the logs.
                tracing::debug!("Unparseable Pi output ({error}): {text}");
                self.log_text(text).await;
                return;
            }
        };
        if output.is_worth_logging() {
            self.log_text(text).await;
        }
        self.dispatch(output);
    }

    fn dispatch(self: &Arc<Self>, output: PiOutput) {
        match output {
            PiOutput::Response(response) => self.route_response(response),
            PiOutput::AgentStart => {
                self.latest_run_errored.store(false, Ordering::SeqCst);
                self.progress
                    .send_modify(|progress| progress.agent_starts += 1);
            }
            PiOutput::AgentSettled { .. } => {
                self.progress
                    .send_modify(|progress| progress.settled_runs += 1);
            }
            PiOutput::MessageEnd {
                message:
                    PiMessage::Assistant(AssistantMessage {
                        stop_reason: Some(stop_reason),
                        ..
                    }),
            } => {
                self.latest_run_errored
                    .store(stop_reason == StopReason::Error, Ordering::SeqCst);
            }
            PiOutput::ExtensionUiRequest(request) => {
                let client = Arc::clone(self);
                tokio::spawn(async move {
                    if let Some(response) = client.ui_handler.respond_to(&request).await
                        && let Err(error) =
                            client.send(&PiCommand::ExtensionUiResponse(response)).await
                    {
                        tracing::warn!("Failed to answer Pi extension dialog: {error}");
                    }
                });
            }
            _ => {}
        }
    }

    fn route_response(&self, response: RpcResponse) {
        let Some(request_id) = response.id.clone() else {
            tracing::debug!("Pi response without id: {response:?}");
            return;
        };
        let sender = self
            .pending_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&request_id);
        if let Some(sender) = sender {
            let _ = sender.send(response);
        }
    }

    async fn log_text(&self, text: &str) {
        if let Err(error) = self.log_writer.log_raw(text).await {
            tracing::debug!("Failed to write Pi log line: {error}");
        }
    }
}
