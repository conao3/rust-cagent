use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout};

use super::protocol::*;

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct CodexClient {
    child: Child,
    writer: tokio::io::BufWriter<tokio::process::ChildStdin>,
    reader: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    pending_notifications: VecDeque<Notification>,
    request_timeout: Duration,
}

impl CodexClient {
    pub async fn spawn(command: &str, cwd: &Path) -> anyhow::Result<Self> {
        Self::spawn_with_timeout(command, cwd, DEFAULT_REQUEST_TIMEOUT).await
    }

    pub async fn spawn_with_timeout(
        command: &str,
        cwd: &Path,
        request_timeout: Duration,
    ) -> anyhow::Result<Self> {
        let mut child = tokio::process::Command::new(command)
            .arg("app-server")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdout"))?;

        Ok(Self {
            child,
            writer: tokio::io::BufWriter::new(stdin),
            reader: BufReader::new(stdout).lines(),
            next_id: 1,
            pending_notifications: VecDeque::new(),
            request_timeout,
        })
    }

    async fn send_request(
        &mut self,
        method: &'static str,
        params: Option<serde_json::Value>,
    ) -> anyhow::Result<serde_json::Value> {
        let id = self.next_id;
        self.next_id += 1;

        let req = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        tracing::debug!(method, id, "sent Codex request");
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;

        let timeout = self.request_timeout;
        let reader = &mut self.reader;
        let pending = &mut self.pending_notifications;

        tokio::time::timeout(timeout, async move {
            loop {
                let raw = reader.next_line().await?.ok_or_else(|| {
                    anyhow::anyhow!("codex stdout closed while waiting for response to {method}")
                })?;

                if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(&raw)
                    && resp.id == id
                {
                    return Ok(resp.result);
                }
                if let Ok(err) = serde_json::from_str::<JsonRpcError>(&raw)
                    && err.id == id
                {
                    match err.error.message.as_deref() {
                        Some(msg) if !msg.is_empty() => anyhow::bail!(
                            "Codex request {method} failed (code={}): {msg}",
                            err.error.code
                        ),
                        _ => {
                            anyhow::bail!("Codex request {method} failed (code={})", err.error.code)
                        }
                    }
                }
                if let Some(notif) = Notification::parse(&raw) {
                    pending.push_back(notif);
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("Codex request {method} timed out after {timeout:?}"))?
    }

    async fn send_notification(
        &mut self,
        method: &'static str,
        params: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        let notif = JsonRpcNotification {
            jsonrpc: "2.0",
            method,
            params,
        };
        let mut line = serde_json::to_string(&notif)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }

    pub async fn initialize(&mut self) -> anyhow::Result<()> {
        let params = InitializeParams {
            client_info: ClientInfo {
                name: "cagent".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        };
        let resp: InitializeResponse = serde_json::from_value(
            self.send_request("initialize", Some(serde_json::to_value(&params)?))
                .await?,
        )?;
        tracing::debug!(user_agent = ?resp.user_agent, "Codex initialized");
        self.send_notification("initialized", None).await?;
        Ok(())
    }

    pub async fn thread_start(&mut self) -> anyhow::Result<String> {
        let params = ThreadStartParams {
            approval_policy: Some("never".to_string()),
        };
        let resp: ThreadStartResponse = serde_json::from_value(
            self.send_request("thread/start", Some(serde_json::to_value(&params)?))
                .await?,
        )?;
        Ok(resp.thread.id)
    }

    pub async fn turn_start(&mut self, thread_id: &str, text: &str) -> anyhow::Result<()> {
        let params = TurnStartParams {
            thread_id: thread_id.to_string(),
            input: vec![UserInput::Text {
                text: text.to_string(),
            }],
        };
        let resp: TurnStartResponse = serde_json::from_value(
            self.send_request("turn/start", Some(serde_json::to_value(&params)?))
                .await?,
        )?;
        tracing::debug!(
            turn_id = %resp.turn.id,
            status = %resp.turn.status,
            "Codex turn started"
        );
        Ok(())
    }

    pub async fn read_notification(&mut self) -> anyhow::Result<Option<Notification>> {
        if let Some(buffered) = self.pending_notifications.pop_front() {
            return Ok(Some(buffered));
        }
        loop {
            let raw = match self.reader.next_line().await? {
                Some(l) => l,
                None => return Ok(None),
            };
            if raw.trim().is_empty() {
                continue;
            }
            return Ok(Notification::parse(&raw));
        }
    }

    pub async fn kill(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn client_sends_jsonrpc_2_0_and_buffers_interleaved_notifications() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log_file = tmp.path().join("requests.jsonl");
        let mock = tmp.path().join("mock-codex.sh");
        // Mock server records incoming lines, emits a notification BEFORE the turn/start response,
        // and verifies jsonrpc == 2.0.
        fs::write(
            &mock,
            format!(
                r#"#!/bin/sh
set -eu
[ "$1" = "app-server" ]
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"userAgent":"mock/1.0"}}}}'
      ;;
    *'"method":"initialized"'*)
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"thread":{{"id":"thr-1"}}}}}}'
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","method":"turn/started","params":{{}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"delta":"early-"}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"turn":{{"id":"t-1","status":"inProgress"}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"delta":"late"}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"turn/completed","params":{{}}}}'
      ;;
  esac
done
"#,
                log_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o755)).unwrap();

        let mut client = CodexClient::spawn(mock.to_str().unwrap(), tmp.path())
            .await
            .expect("spawn");
        client.initialize().await.expect("init");
        let thread_id = client.thread_start().await.expect("thread_start");
        assert_eq!(thread_id, "thr-1");

        client
            .turn_start(&thread_id, "line1\nline2")
            .await
            .expect("turn_start");

        assert_eq!(
            client.read_notification().await.unwrap(),
            Some(Notification::TurnStarted)
        );
        assert_eq!(
            client.read_notification().await.unwrap(),
            Some(Notification::AgentMessageDelta {
                delta: "early-".to_string()
            })
        );
        assert_eq!(
            client.read_notification().await.unwrap(),
            Some(Notification::AgentMessageDelta {
                delta: "late".to_string()
            })
        );
        assert_eq!(
            client.read_notification().await.unwrap(),
            Some(Notification::TurnCompleted)
        );

        let sent = fs::read_to_string(&log_file).unwrap();
        for raw_line in sent.lines() {
            let v: serde_json::Value = serde_json::from_str(raw_line).unwrap();
            assert_eq!(v["jsonrpc"], "2.0");
        }
        client.kill().await;
    }

    #[tokio::test]
    async fn client_times_out_when_server_hangs_and_surfaces_error_detail_message() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let hang_mock = tmp.path().join("hang-codex.sh");
        fs::write(&hang_mock, "#!/bin/sh\nsleep 10\n").unwrap();
        fs::set_permissions(&hang_mock, fs::Permissions::from_mode(0o755)).unwrap();

        let mut client = CodexClient::spawn_with_timeout(
            hang_mock.to_str().unwrap(),
            tmp.path(),
            Duration::from_millis(80),
        )
        .await
        .expect("spawn");
        let err = client.initialize().await.expect_err("must time out");
        assert!(err.to_string().contains("timed out"));
        client.kill().await;

        let err_mock = tmp.path().join("err-codex.sh");
        fs::write(
            &err_mock,
            "#!/bin/sh\nIFS= read -r _line\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32602,\"message\":\"bad params\"}}'\n",
        )
        .unwrap();
        fs::set_permissions(&err_mock, fs::Permissions::from_mode(0o755)).unwrap();
        let mut client = CodexClient::spawn(err_mock.to_str().unwrap(), tmp.path())
            .await
            .expect("spawn");
        let err = client.initialize().await.expect_err("must fail");
        assert!(err.to_string().contains("-32602"));
        assert!(err.to_string().contains("bad params"));
        client.kill().await;
    }
}
