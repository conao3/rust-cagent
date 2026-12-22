use std::path::Path;

use crate::session::{fifo, message, store};

use super::client::CodexClient;
use super::protocol::{Notification, ThreadItem};

fn emit_session_message(
    broadcast_tx: &tokio::sync::mpsc::UnboundedSender<String>,
    msg: &message::SessionMessage,
) {
    if let Ok(json) = serde_json::to_string(msg) {
        let _ = broadcast_tx.send(json);
    }
}

pub async fn run_server_at(
    root: &Path,
    session_id: &str,
    codex_command: &str,
    initial_prompt: Option<&str>,
    cwd: &Path,
) -> anyhow::Result<()> {
    let send_fifo_path = store::message_send_fifo_path_at(root, session_id);
    let receive_fifo_path = store::message_receive_fifo_path_at(root, session_id);

    store::write_meta_at(root, session_id, cwd)?;

    let mut client = CodexClient::spawn(codex_command, cwd).await?;
    client.initialize().await?;
    let thread_id = client.thread_start().await?;

    tracing::info!("Codex thread started");

    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    fifo::start_prompt_fifo_reader(&send_fifo_path, prompt_tx.clone());

    if let Some(prompt) = initial_prompt {
        let _ = prompt_tx.send(prompt.to_string());
    }

    let (session_tx, session_rx) = tokio::sync::mpsc::unbounded_channel();
    let _broadcast_handle = fifo::start_fifo_broadcast(receive_fifo_path, session_rx);

    'session: loop {
        let prompt = match prompt_rx.recv().await {
            Some(p) => p,
            None => break 'session,
        };

        emit_session_message(
            &session_tx,
            &message::SessionMessage::User {
                message: message::MessageBody {
                    content: vec![message::ContentBlock::Text {
                        text: prompt.clone(),
                    }],
                },
            },
        );

        if let Err(e) = client.turn_start(&thread_id, &prompt).await {
            tracing::error!("turn_start failed: {e}");
            break 'session;
        }

        let mut agent_text = String::new();
        loop {
            match client.read_notification().await {
                Ok(Some(Notification::AgentMessageDelta { delta })) => {
                    agent_text.push_str(&delta);
                }
                Ok(Some(Notification::ItemCompleted { item })) => {
                    let blocks = match &item {
                        ThreadItem::AgentMessage { text } if !text.is_empty() => {
                            agent_text.clear();
                            vec![message::ContentBlock::Text { text: text.clone() }]
                        }
                        ThreadItem::Reasoning { summary } if !summary.is_empty() => {
                            vec![message::ContentBlock::Thinking {
                                thinking: summary.join("\n"),
                            }]
                        }
                        ThreadItem::CommandExecution { command, exit_code }
                            if !command.is_empty() =>
                        {
                            let input = match exit_code {
                                Some(code) => {
                                    serde_json::json!({ "command": command, "exit_code": code })
                                }
                                None => serde_json::json!({ "command": command }),
                            };
                            vec![message::ContentBlock::ToolUse {
                                name: "command_execution".to_string(),
                                input,
                            }]
                        }
                        _ => vec![],
                    };
                    if !blocks.is_empty() {
                        emit_session_message(
                            &session_tx,
                            &message::SessionMessage::Assistant {
                                message: message::MessageBody { content: blocks },
                            },
                        );
                    }
                }
                Ok(Some(Notification::TurnCompleted)) => {
                    if !agent_text.is_empty() {
                        emit_session_message(
                            &session_tx,
                            &message::SessionMessage::Assistant {
                                message: message::MessageBody {
                                    content: vec![message::ContentBlock::Text {
                                        text: std::mem::take(&mut agent_text),
                                    }],
                                },
                            },
                        );
                    }
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    tracing::info!("codex stdout closed");
                    break 'session;
                }
                Err(e) => {
                    tracing::error!("read notification error: {e}");
                    break 'session;
                }
            }
        }
    }

    client.kill().await;
    store::cleanup_session_dir_at(root, session_id);

    Ok(())
}

pub async fn run_server(
    session_id: &str,
    codex_command: &str,
    initial_prompt: Option<&str>,
    cwd: &Path,
) -> anyhow::Result<()> {
    let root = store::session_root()?;
    run_server_at(&root, session_id, codex_command, initial_prompt, cwd).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    use tokio::io::AsyncBufReadExt;

    #[tokio::test]
    async fn multiline_prompt_runs_single_turn_and_worker_exits_on_codex_eof() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        let workdir = tmp.path().join("workdir");
        fs::create_dir_all(&workdir).unwrap();

        let turn_log = tmp.path().join("turns.jsonl");
        let mock = tmp.path().join("mock-codex-worker.sh");
        // Processes two turns:
        // Turn 1: echoes receipt and completes turn.
        // Turn 2 ("quit"): closes stdout (EOF) mid-turn so worker must exit outer loop & cleanup.
        fs::write(
            &mock,
            format!(
                r#"#!/bin/sh
set -eu
turn_count=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"userAgent":"mock"}}}}'
      ;;
    *'"method":"initialized"'*)
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"thread":{{"id":"thr-42"}}}}}}'
      ;;
    *'"method":"turn/start"'*)
      turn_count=$((turn_count + 1))
      printf '%s\n' "$line" >> '{}'
      if [ "$turn_count" -eq 1 ]; then
        printf '%s\n' '{{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"delta":"ack-multiline"}}}}'
        printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"turn":{{"id":"t-1","status":"inProgress"}}}}}}'
        printf '%s\n' '{{"jsonrpc":"2.0","method":"turn/completed","params":{{}}}}'
      else
        printf '%s\n' '{{"jsonrpc":"2.0","id":4,"result":{{"turn":{{"id":"t-2","status":"inProgress"}}}}}}'
        exit 0
      fi
      ;;
  esac
done
"#,
                turn_log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o755)).unwrap();

        let sid = "codex-e2e";
        let session_dir = store::create_session_dir_at(&root, sid).expect("create dir");
        let recv_fifo = store::message_receive_fifo_path_at(&root, sid);

        let root_clone = root.clone();
        let mock_cmd = mock.to_string_lossy().into_owned();
        let wd_clone = workdir.clone();
        let worker = tokio::spawn(async move {
            run_server_at(&root_clone, sid, &mock_cmd, None, &wd_clone).await
        });

        // Connect read-only subscriber and wait for worker input FIFO reader to open.
        let recv_file = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::fs::OpenOptions::new().read(true).open(&recv_fifo),
        )
        .await
        .expect("open recv timeout")
        .expect("open recv");
        let mut recv_lines = tokio::io::BufReader::new(recv_file).lines();

        let multiline = "first line\nsecond line\nthird line";
        for _ in 0..50 {
            match fifo::send_prompt_at(&root, sid, multiline) {
                Ok(()) => break,
                Err(fifo::SendPromptError::TargetNotRunning(_)) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(other) => panic!("unexpected send error: {other}"),
            }
        }

        // Expect User message followed by Assistant message for the single multi-line turn.
        let user_line = tokio::time::timeout(Duration::from_secs(3), recv_lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let user_msg: message::SessionMessage = serde_json::from_str(&user_line).unwrap();
        assert_eq!(
            user_msg,
            message::SessionMessage::User {
                message: message::MessageBody {
                    content: vec![message::ContentBlock::Text {
                        text: multiline.to_string()
                    }]
                }
            }
        );

        let asst_line = tokio::time::timeout(Duration::from_secs(3), recv_lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let asst_msg: message::SessionMessage = serde_json::from_str(&asst_line).unwrap();
        assert_eq!(
            asst_msg,
            message::SessionMessage::Assistant {
                message: message::MessageBody {
                    content: vec![message::ContentBlock::Text {
                        text: "ack-multiline".to_string()
                    }]
                }
            }
        );

        // Verify mock codex received ONLY 1 turn/start request containing all 3 lines.
        let turns = fs::read_to_string(&turn_log).unwrap();
        let turn_lines: Vec<&str> = turns.lines().collect();
        assert_eq!(
            turn_lines.len(),
            1,
            "multiline prompt must be a single turn"
        );
        let turn_req: serde_json::Value = serde_json::from_str(turn_lines[0]).unwrap();
        assert_eq!(turn_req["params"]["input"][0]["text"], multiline);

        // Trigger second turn where mock codex closes stdout (EOF).
        fifo::send_prompt_at(&root, sid, "trigger-eof").expect("send second prompt");

        // Worker must exit cleanly and remove the session directory; subscriber must hit EOF.
        tokio::time::timeout(Duration::from_secs(3), worker)
            .await
            .expect("worker must exit on codex stdout EOF")
            .expect("join")
            .expect("run_server_at");
        assert!(
            !session_dir.exists(),
            "session dir must be cleaned up on codex EOF"
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(_line) = recv_lines.next_line().await.unwrap() {}
        })
        .await
        .expect("subscriber must receive EOF after worker exit");
    }
}
