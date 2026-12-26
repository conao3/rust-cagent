//! ACP v1 over newline-delimited JSON-RPC. Only one prompt is in flight.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::time::timeout;

use crate::session::message::{ContentBlock, MessageBody, SessionMessage};
use crate::session::{fifo, output, store};

struct Client {
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Client {
    async fn send(&mut self, frame: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        self.input.write_all(&bytes).await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    async fn read(&mut self) -> Result<Value> {
        let line = self
            .lines
            .next_line()
            .await?
            .context("ACP agent closed stdout")?;
        let frame: Value = serde_json::from_str(&line).context("invalid ACP frame")?;
        ensure!(frame["jsonrpc"] == "2.0", "invalid ACP JSON-RPC version");
        Ok(frame)
    }

    // Requests from the agent have their own ID space. Never grant a permission
    // on behalf of a non-interactive user.
    async fn respond(&mut self, frame: &Value) -> Result<()> {
        let id = &frame["id"];
        let response = if frame["method"] == "session/request_permission" {
            json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
        } else {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
        };
        self.send(response).await
    }

    async fn handshake(&mut self, method: &str, params: Value) -> Result<Value> {
        timeout(Duration::from_secs(30), async {
            let id = self.request(method, params).await?;
            loop {
                let frame = self.read().await?;
                if frame.get("method").is_some() {
                    if frame.get("id").is_some() {
                        self.respond(&frame).await?;
                    }
                } else if frame["id"] == id {
                    return result(frame, method);
                }
            }
        })
        .await
        .with_context(|| format!("ACP {method} timed out"))?
    }

    async fn initialize(&mut self, cwd: &Path) -> Result<String> {
        let init = self
            .handshake(
                "initialize",
                json!({
                    "protocolVersion":1, "clientCapabilities":{},
                    "clientInfo":{"name":"cagent","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        ensure!(
            init["protocolVersion"] == 1,
            "unsupported ACP protocol version"
        );
        let cwd = std::path::absolute(cwd)?;
        let session = self
            .handshake(
                "session/new",
                json!({
                    "cwd":cwd.to_str().context("ACP requires a UTF-8 working directory")?,
                    "mcpServers":[]
                }),
            )
            .await?;
        Ok(session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("missing ACP session ID")?
            .to_owned())
    }

    async fn run(
        &mut self,
        session: &str,
        mut prompts: mpsc::UnboundedReceiver<String>,
        log: UnboundedSender<String>,
    ) -> Result<()> {
        let mut pending = None;
        let mut reply = String::new();
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        loop {
            let frame = tokio::select! {
                _ = terminate.recv() => break,
                _ = interrupt.recv() => break,
                prompt = prompts.recv(), if pending.is_none() => {
                    let Some(prompt) = prompt else { break };
                    let params = json!({"sessionId":session,"prompt":[{"type":"text","text":prompt}]});
                    emit(&log, SessionMessage::User { message: text_body(prompt) })?;
                    pending = Some(self.request("session/prompt", params).await?);
                    continue;
                }
                frame = self.read() => frame?,
            };
            if let Some(method) = frame.get("method") {
                if frame.get("id").is_some() {
                    self.respond(&frame).await?;
                } else if pending.is_some()
                    && method == "session/update"
                    && frame["params"]["sessionId"] == session
                {
                    update(&frame["params"]["update"], &mut reply, &log)?;
                }
            } else if pending.is_some() && frame["id"].as_u64() == pending {
                let response = result(frame, "session/prompt")?;
                ensure!(
                    response["stopReason"].is_string(),
                    "missing ACP stop reason"
                );
                emit(
                    &log,
                    SessionMessage::Assistant {
                        message: text_body(std::mem::take(&mut reply)),
                    },
                )?;
                pending = None;
            }
        }
        if pending.is_some() {
            let _ = timeout(
                Duration::from_millis(100),
                self.send(json!({
                    "jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}
                })),
            )
            .await;
        }
        Ok(())
    }
}

fn result(mut frame: Value, method: &str) -> Result<Value> {
    if let Some(error) = frame.get("error") {
        anyhow::bail!(
            "ACP {method} failed (code {})",
            error["code"].as_i64().unwrap_or_default()
        );
    }
    ensure!(frame["result"].is_object(), "invalid ACP {method} response");
    Ok(frame["result"].take())
}

fn text_body(text: String) -> MessageBody {
    MessageBody {
        content: vec![ContentBlock::Text { text }],
    }
}

fn emit(log: &UnboundedSender<String>, message: SessionMessage) -> Result<()> {
    log.send(serde_json::to_string(&message)?)
        .map_err(|_| anyhow::anyhow!("session output closed"))
}

fn update(update: &Value, reply: &mut String, log: &UnboundedSender<String>) -> Result<()> {
    // Stream deltas to attached clients and deliver one complete reply to Telegram.
    if update["sessionUpdate"] == "agent_message_chunk"
        && update["content"]["type"] == "text"
        && let Some(text) = update["content"]["text"].as_str()
    {
        reply.push_str(text);
        emit(log, SessionMessage::Progress(json!({"delta":text})))?;
    }
    Ok(())
}

pub async fn run_server(id: &str, command: &str, initial: Option<&str>, cwd: &Path) -> Result<()> {
    let root = store::session_root()?;
    store::write_meta_at(&root, id, cwd)?;
    let result = run_worker(&root, id, command, initial, cwd).await;
    store::cleanup_session_dir_at(&root, id);
    result
}

async fn run_worker(
    root: &Path,
    id: &str,
    command: &str,
    initial: Option<&str>,
    cwd: &Path,
) -> Result<()> {
    let mut child = Command::new(command)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting ACP agent")?;
    let mut client = Client {
        input: child.stdin.take().context("missing ACP stdin")?,
        lines: BufReader::new(child.stdout.take().context("missing ACP stdout")?).lines(),
        next_id: 1,
    };
    let session = match client.initialize(cwd).await {
        Ok(session) => session,
        Err(error) => {
            let _ = child.kill().await;
            return Err(error);
        }
    };
    let (tx, rx) = mpsc::unbounded_channel();
    if let Some(prompt) = initial {
        tx.send(prompt.to_owned())?;
    }
    fifo::start_prompt_fifo_reader(&store::message_send_fifo_path_at(root, id), tx);
    let (log, lines) = mpsc::unbounded_channel();
    let writer = output::start_output_writer(&store::output_log_path_at(root, id), lines);
    let result = client.run(&session, rx, log).await;
    // ACP shutdown is EOF on stdin. Keep stdout open for the final response.
    drop(client.input);
    if timeout(Duration::from_millis(150), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    writer.await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_incompatible_or_incomplete_handshakes_before_opening_fifo() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("agent");
        for (script, expected) in [
            ("exit 0", "closed stdout"),
            ("echo invalid", "invalid ACP frame"),
            (
                r#"echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":2}}'"#,
                "unsupported ACP protocol version",
            ),
            (
                r#"echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
                read -r request
                echo '{"jsonrpc":"2.0","id":2,"result":{}}'"#,
                "missing ACP session ID",
            ),
        ] {
            crate::test_support::write_executable(
                &agent,
                &format!("#!/bin/sh\nread -r request\n{script}\n"),
            );
            let err = run_worker(
                tmp.path(),
                "test",
                agent.to_str().unwrap(),
                None,
                tmp.path(),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn errors_omit_agent_payloads() {
        let frame = json!({"error":{"code":-32000,"message":"secret","data":"private"}});
        let error = result(frame, "session/prompt").unwrap_err();
        assert_eq!(error.to_string(), "ACP session/prompt failed (code -32000)");
        assert!(result(json!({"result":null}), "initialize").is_err());
    }
}
