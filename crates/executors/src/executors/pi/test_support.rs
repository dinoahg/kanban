//! In-memory stand-in for a `pi --mode rpc` process, for testing the RPC client and sessions.
//!
//! ```ignore
//! let (client, mut pi) = connect_fake_pi(CancellationToken::new());
//! let command = pi.next_command().await;       // what the client wrote to Pi's stdin
//! pi.respond_to(&command, json!({})).await;    // what Pi would write to stdout
//! ```

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio_util::sync::CancellationToken;

use super::{extension_ui::ExtensionUiHandler, rpc_client::PiRpcClient};
use crate::executors::codex::client::LogWriter;

pub struct FakePi {
    commands: Lines<BufReader<DuplexStream>>,
    output: Option<DuplexStream>,
}

/// A client wired to a [`FakePi`]; log lines are discarded.
pub fn connect_fake_pi(cancel: CancellationToken) -> (Arc<PiRpcClient>, FakePi) {
    let (client_stdin, pi_stdin) = tokio::io::duplex(64 * 1024);
    let (pi_stdout, client_stdout) = tokio::io::duplex(64 * 1024);
    let log_writer = LogWriter::new(tokio::io::sink());
    let ui_handler = ExtensionUiHandler::new(None, log_writer.clone(), cancel.clone());
    let client = PiRpcClient::start(client_stdin, client_stdout, log_writer, ui_handler, cancel);
    let fake_pi = FakePi {
        commands: BufReader::new(pi_stdin).lines(),
        output: Some(pi_stdout),
    };
    (client, fake_pi)
}

impl FakePi {
    /// The next command the client wrote to Pi's stdin, or `None` once the client closed it.
    pub async fn try_next_command(&mut self) -> Option<Value> {
        let line = self.commands.next_line().await.unwrap()?;
        Some(serde_json::from_str(&line).expect("the client writes JSON lines"))
    }

    pub async fn next_command(&mut self) -> Value {
        self.try_next_command()
            .await
            .expect("the client closed Pi's stdin")
    }

    /// Read the next command, check its type and answer it successfully with `data`.
    pub async fn answer(&mut self, expected_type: &str, data: Value) {
        let command = self.next_command().await;
        assert_eq!(
            command["type"], expected_type,
            "unexpected command {command}"
        );
        self.respond_to(&command, data).await;
    }

    pub async fn respond_to(&mut self, command: &Value, data: Value) {
        self.send_record(json!({
            "id": command["id"],
            "type": "response",
            "command": command["type"],
            "success": true,
            "data": data,
        }))
        .await;
    }

    pub async fn send_record(&mut self, record: Value) {
        self.write_raw(&format!("{record}\n")).await;
    }

    pub async fn write_raw(&mut self, text: &str) {
        let output = self.output.as_mut().expect("Pi output already closed");
        output.write_all(text.as_bytes()).await.unwrap();
        output.flush().await.unwrap();
    }

    /// End Pi's stdout, like a process that exited.
    pub fn exit(&mut self) {
        self.output.take();
    }

    /// Behave like Pi after the run: exit once the client closes stdin.
    pub async fn exit_when_stdin_closes(&mut self) {
        while self.try_next_command().await.is_some() {}
        self.exit();
    }
}
