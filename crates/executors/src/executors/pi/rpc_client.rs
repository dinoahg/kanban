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
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Mutex, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

use super::{
    extension_ui::ExtensionUiHandler,
    protocol::{
        AssistantMessage, ExtensionUiResponse, PiCommand, PiMessage, PiOutput, RpcRequest,
        RpcResponse, StopReason,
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
    stdin: Mutex<Option<Box<dyn AsyncWrite + Send + Unpin>>>,
    pending_responses: PendingResponses,
    next_request_id: AtomicU64,
    progress: watch::Sender<RunProgress>,
    log_writer: LogWriter,
    ui_handler: ExtensionUiHandler,
    /// True while the latest assistant message of the current run ended in an error.
    latest_run_errored: AtomicBool,
}

impl PiRpcClient {
    /// Take over Pi's pipes (the child's stdin and stdout) and start reading its output.
    ///
    /// When `cancel` fires, Pi is asked to `abort` the active run; the run then
    /// settles normally.
    pub fn start(
        stdin: impl AsyncWrite + Send + Unpin + 'static,
        stdout: impl AsyncRead + Send + Unpin + 'static,
        log_writer: LogWriter,
        ui_handler: ExtensionUiHandler,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        let client = Arc::new(Self {
            stdin: Mutex::new(Some(Box::new(stdin))),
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
        // The reader marks the output closed before it clears the table, so a request
        // inserted after the clear is always noticed here.
        if self.progress().output_closed {
            return Err(pi_exited_error());
        }
        self.write_command(Some(request_id), command).await?;
        response_receiver.await.map_err(|_| pi_exited_error())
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

    /// Close Pi's stdin, which is its request to shut down, without waiting for it to do so.
    pub async fn close_input(&self) {
        self.stdin.lock().await.take();
    }

    /// Close Pi's stdin and wait (a limited time) for it to finish.
    pub async fn shutdown(&self) {
        self.close_input().await;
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

    async fn read_output(
        self: Arc<Self>,
        stdout: impl AsyncRead + Unpin,
        cancel: CancellationToken,
    ) {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut abort_sent = false;
        loop {
            // `line` is only cleared after a complete line was handled: when the cancel branch wins
            // the `select!`, `read_until` keeps the bytes it already read for the next iteration.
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
                    Ok(_) => {
                        self.handle_line(&line).await;
                        line.clear();
                    }
                    Err(error) => {
                        tracing::error!("Error reading Pi stdout: {error}");
                        break;
                    }
                },
            }
        }
        self.progress
            .send_modify(|progress| progress.output_closed = true);
        // Dropping the senders fails requests that can no longer be answered.
        self.pending_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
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
                if let Some(cancellation) = ExtensionUiResponse::for_unparseable_request(text) {
                    self.answer_dialog_in_background(std::future::ready(Some(cancellation)));
                }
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
                self.answer_dialog_in_background(async move {
                    client.ui_handler.respond_to(&request).await
                });
            }
            _ => {}
        }
    }

    /// Dialogs can wait for the user for a long time, so they never block the reader.
    fn answer_dialog_in_background(
        self: &Arc<Self>,
        response: impl Future<Output = Option<ExtensionUiResponse>> + Send + 'static,
    ) {
        let client = Arc::clone(self);
        tokio::spawn(async move {
            if let Some(response) = response.await
                && let Err(error) = client.send(&PiCommand::ExtensionUiResponse(response)).await
            {
                tracing::warn!("Failed to answer Pi extension dialog: {error}");
            }
        });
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

fn pi_exited_error() -> ExecutorError {
    ExecutorError::Io(std::io::Error::other(
        "Pi exited before answering the command",
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::executors::pi::test_support::connect_fake_pi;

    #[tokio::test]
    async fn responses_are_routed_to_the_request_with_the_same_id() {
        let (client, mut pi) = connect_fake_pi(CancellationToken::new());
        let request = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.request(&PiCommand::GetState).await }
        });
        pi.answer("get_state", json!({"sessionId": "s1"})).await;
        let response = request.await.unwrap().unwrap();
        assert_eq!(response.data.unwrap()["sessionId"], "s1");
    }

    #[tokio::test]
    async fn requests_fail_when_pi_exits_before_answering() {
        let (client, mut pi) = connect_fake_pi(CancellationToken::new());
        let request = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.request(&PiCommand::GetState).await }
        });
        pi.next_command().await;
        pi.exit();
        assert!(request.await.unwrap().is_err());
        // A request made after the output ended fails immediately instead of hanging.
        assert!(client.request(&PiCommand::GetState).await.is_err());
    }

    #[tokio::test]
    async fn settling_before_the_prompt_response_is_not_missed() {
        let (client, mut pi) = connect_fake_pi(CancellationToken::new());
        let baseline = client.progress();
        let request = tokio::spawn({
            let client = Arc::clone(&client);
            async move {
                client
                    .request(&PiCommand::Prompt {
                        message: "hi".into(),
                    })
                    .await
            }
        });
        let command = pi.next_command().await;
        pi.send_record(json!({"type": "agent_start"})).await;
        pi.send_record(json!({"type": "agent_settled", "aborted": false}))
            .await;
        pi.respond_to(&command, json!({"disposition": "started"}))
            .await;
        request.await.unwrap().unwrap();
        client.wait_for_settled(baseline).await;
        assert_eq!(client.progress().settled_runs, 1);
    }

    #[tokio::test]
    async fn lines_are_split_on_line_feed_only() {
        let (client, mut pi) = connect_fake_pi(CancellationToken::new());
        // U+2028 is valid inside a JSON string and must not split the record.
        pi.write_raw("{\"type\":\"extension_error\",\"extensionPath\":\"a\u{2028}b\",\"event\":\"e\",\"error\":\"x\"}\r\n")
            .await;
        pi.send_record(json!({"type": "agent_start"})).await;
        client
            .progress
            .subscribe()
            .wait_for(|progress| progress.agent_starts == 1)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cancelling_sends_abort_and_keeps_a_partially_read_line() {
        let cancel = CancellationToken::new();
        let (client, mut pi) = connect_fake_pi(cancel.clone());
        pi.write_raw(r#"{"type":"agent_"#).await;
        // Let the reader consume the partial line before the cancel branch wins the select.
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        assert_eq!(pi.next_command().await, json!({"type": "abort"}));

        pi.write_raw("start\"}\n").await;
        client
            .progress
            .subscribe()
            .wait_for(|progress| progress.agent_starts == 1)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unparseable_dialog_requests_are_cancelled_so_pi_does_not_wait() {
        let (_client, mut pi) = connect_fake_pi(CancellationToken::new());
        // `select` without its required `options`.
        pi.send_record(
            json!({"type": "extension_ui_request", "id": "d1", "method": "select", "title": "t"}),
        )
        .await;
        assert_eq!(
            pi.next_command().await,
            json!({"type": "extension_ui_response", "id": "d1", "cancelled": true})
        );
        // A method this executor has never heard of is cancelled as well.
        pi.send_record(json!({"type": "extension_ui_request", "id": "d2", "method": "future"}))
            .await;
        assert_eq!(
            pi.next_command().await,
            json!({"type": "extension_ui_response", "id": "d2", "cancelled": true})
        );
    }
}
