use std::io::{BufRead, BufReader};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::session::{fifo, message, store};

use super::client::CodexClient;
use super::protocol::{Notification, ThreadItem};

fn start_fifo_line_reader(fifo_path: &Path, tx: tokio::sync::mpsc::UnboundedSender<String>) {
    let fifo_path = fifo_path.to_path_buf();
    std::thread::spawn(move || {
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo_path)
        {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("failed to open FIFO: {e}");
                return;
            }
        };

        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }

        let reader = BufReader::new(file);
        for line in reader.lines() {
            match line {
                Ok(l) if !l.is_empty() => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
}

fn emit_session_message(
    broadcast_tx: &tokio::sync::mpsc::UnboundedSender<String>,
    msg: &message::SessionMessage,
) {
    if let Ok(json) = serde_json::to_string(msg) {
        let _ = broadcast_tx.send(json);
    }
}

pub async fn run_server(
    session_id: &str,
    codex_command: &str,
    initial_prompt: Option<&str>,
    cwd: &Path,
) -> anyhow::Result<()> {
    let send_fifo_path = store::message_send_fifo_path(session_id)?;
    let receive_fifo_path = store::message_receive_fifo_path(session_id)?;

    store::write_meta(session_id, cwd)?;

    let mut client = CodexClient::spawn(codex_command, cwd).await?;
    client.initialize().await?;
    let thread_id = client.thread_start().await?;

    tracing::info!("Codex thread started");

    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    start_fifo_line_reader(&send_fifo_path, prompt_tx.clone());

    if let Some(prompt) = initial_prompt {
        let _ = prompt_tx.send(prompt.to_string());
    }

    let (session_tx, session_rx) = tokio::sync::mpsc::unbounded_channel();
    let _broadcast_tx = fifo::start_fifo_broadcast(receive_fifo_path, session_rx);

    loop {
        let prompt = match prompt_rx.recv().await {
            Some(p) => p,
            None => break,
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
            break;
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
                        ThreadItem::CommandExecution { command, .. } if !command.is_empty() => {
                            vec![message::ContentBlock::ToolUse {
                                name: "command_execution".to_string(),
                                input: serde_json::json!({ "command": command }),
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
                    break;
                }
                Err(e) => {
                    tracing::error!("read notification error: {e}");
                    break;
                }
            }
        }
    }

    client.kill().await;
    store::cleanup_session_dir(session_id);

    Ok(())
}
