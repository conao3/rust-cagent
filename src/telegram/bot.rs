use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::ChatAction;
use teloxide::update_listeners::Polling;
use tokio::io::AsyncBufReadExt;
use tokio::sync::RwLock;
use tokio::task::AbortHandle;

use crate::session::{
    self, SessionAgent, SpawnSessionOptions, fifo as session_fifo, message as session_message,
    store as session_store,
};

use super::config::{self, AgentType};
use super::format;
use super::mapping::{ConversationKey, SessionMap};

#[derive(Clone)]
struct ClaudeCommand(Arc<String>);

#[derive(Clone)]
struct CodexCommand(Arc<String>);

#[derive(Clone)]
struct WorkingDir(Arc<PathBuf>);

fn request_error_kind(error: &RequestError) -> &'static str {
    match error {
        RequestError::Api(_) => "API error",
        RequestError::MigrateToChatId(_) => "chat migrated",
        RequestError::RetryAfter(_) => "rate limited",
        RequestError::Network(_) => "network error",
        RequestError::InvalidJson { .. } => "invalid response",
        RequestError::Io(_) => "I/O error",
    }
}

fn setup_retry_delay(error: &RequestError, attempt: u32) -> Option<Duration> {
    if attempt >= 2 {
        return None;
    }
    match error {
        RequestError::Network(_) => Some(Duration::from_secs(1 << attempt)),
        RequestError::RetryAfter(seconds) if seconds.duration() <= Duration::from_secs(30) => {
            Some(seconds.duration())
        }
        _ => None,
    }
}

async fn has_webhook<F>(mut request: impl FnMut() -> F) -> anyhow::Result<bool>
where
    F: Future<Output = Result<bool, RequestError>>,
{
    for attempt in 0..=2 {
        match request().await {
            Ok(configured) => return Ok(configured),
            Err(error) => {
                let kind = request_error_kind(&error);
                if let Some(delay) = setup_retry_delay(&error, attempt) {
                    tracing::warn!(kind, "Telegram webhook check failed; retrying");
                    tokio::time::sleep(delay).await;
                } else {
                    anyhow::bail!("could not check Telegram webhook: {kind}");
                }
            }
        }
    }
    unreachable!()
}

fn resolve_working_dir(configured: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match configured {
        Some(wd) => {
            anyhow::ensure!(
                wd.is_dir(),
                "Telegram working_dir is not an existing directory: {}",
                wd.display()
            );
            Ok(wd)
        }
        None => Ok(std::env::current_dir()?),
    }
}

pub async fn start() -> anyhow::Result<()> {
    tracing::info!("telegram bot starting");
    let cfg = config::load()?;

    let working_dir = WorkingDir(Arc::new(resolve_working_dir(cfg.telegram.working_dir)?));
    tracing::info!("Telegram session working_dir: {}", working_dir.0.display());

    let agent_type: Arc<AgentType> = Arc::new(cfg.agent);
    let claude_command = ClaudeCommand(Arc::new(
        cfg.claude_command.unwrap_or_else(|| "claude".to_string()),
    ));
    let claude_config_dir: Arc<Option<String>> = Arc::new(
        cfg.claude_config_dir
            .map(|p| p.to_string_lossy().into_owned()),
    );
    let codex_command = CodexCommand(Arc::new(
        cfg.codex_command.unwrap_or_else(|| "codex".to_string()),
    ));

    let bot = Bot::new(&cfg.telegram.token);
    let state_dir = crate::server::server_state_dir()?;
    let session_map = SessionMap::load(state_dir.join("telegram-mapping.json"))?;
    anyhow::ensure!(
        !has_webhook(|| async { bot.get_webhook_info().await.map(|info| info.url.is_some()) })
            .await?,
        "Telegram already has a webhook configured; remove it before starting polling"
    );
    let listener = Polling::builder(bot.clone())
        .timeout(Duration::from_secs(10))
        .build();
    let active_subscribers: Arc<RwLock<HashMap<String, AbortHandle>>> =
        Arc::new(RwLock::new(HashMap::new()));

    let handler = Update::filter_message().endpoint(handle_message);

    tracing::info!("telegram bot dispatcher starting");
    Dispatcher::builder(bot.clone(), handler)
        .dependencies(dptree::deps![
            agent_type,
            claude_command,
            claude_config_dir,
            codex_command,
            working_dir,
            session_map,
            active_subscribers,
            bot.clone()
        ])
        .default_handler(|_| async {})
        .error_handler(Arc::new(|_: anyhow::Error| async {
            tracing::warn!("could not handle Telegram message");
        }))
        .build()
        .try_dispatch_with_listener(
            listener,
            Arc::new(|error: RequestError| async move {
                tracing::warn!(kind = request_error_kind(&error), "Telegram polling failed");
            }),
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Telegram polling startup failed: {}",
                request_error_kind(&error)
            )
        })?;

    tracing::info!("telegram bot dispatcher stopped");
    Ok(())
}

fn spawn_options<'a>(
    agent_type: &AgentType,
    claude_command: &'a str,
    claude_config_dir: Option<&'a str>,
    codex_command: &'a str,
    initial_prompt: Option<&'a str>,
    cwd: &'a Path,
) -> SpawnSessionOptions<'a> {
    match agent_type {
        AgentType::Claude => SpawnSessionOptions {
            agent: SessionAgent::Claude,
            agent_command: claude_command,
            claude_config_dir,
            initial_prompt,
            cwd,
        },
        AgentType::Codex => SpawnSessionOptions {
            agent: SessionAgent::Codex,
            agent_command: codex_command,
            claude_config_dir: None,
            initial_prompt,
            cwd,
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_message(
    bot: Bot,
    msg: Message,
    agent_type: Arc<AgentType>,
    claude_command: ClaudeCommand,
    claude_config_dir: Arc<Option<String>>,
    codex_command: CodexCommand,
    working_dir: WorkingDir,
    session_map: SessionMap,
    active_subscribers: Arc<RwLock<HashMap<String, AbortHandle>>>,
) -> anyhow::Result<()> {
    let text = match msg.text() {
        Some(t) => t.to_string(),
        None => return Ok(()),
    };

    let key = ConversationKey::from_message(&msg);
    let derived_session_id = key.session_id();
    let chat_id = ChatId(key.chat_id);
    tracing::debug!("received Telegram text message");

    if text == "/new" {
        if let Some(handle) = active_subscribers.write().await.remove(&derived_session_id) {
            handle.abort();
        }
        {
            let (at, sid, cc, ccd, coc, wd) = (
                agent_type.clone(),
                derived_session_id.clone(),
                claude_command.0.clone(),
                claude_config_dir.clone(),
                codex_command.0.clone(),
                working_dir.0.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let opts = spawn_options(
                    &at,
                    &cc,
                    (*ccd).as_deref(),
                    &coc,
                    Some("session renewed"),
                    &wd,
                );
                session::respawn_session(&sid, &opts)
            })
            .await??
        };
        record_mapping(&session_map, &key).await;

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let abort_handle = spawn_output_subscriber(
            bot.clone(),
            derived_session_id.clone(),
            key.clone(),
            ready_tx,
        );
        active_subscribers
            .write()
            .await
            .insert(derived_session_id, abort_handle);
        let _ = ready_rx.await;

        let mut req = bot.send_message(chat_id, "Session renewed.");
        if let Some(thread_id) = key.thread_id {
            req = req.message_thread_id(thread_id);
        }
        let _ = req.await;
        return Ok(());
    }

    let mut typing_req = bot.send_chat_action(chat_id, ChatAction::Typing);
    if let Some(thread_id) = key.thread_id {
        typing_req = typing_req.message_thread_id(thread_id);
    }
    let _ = typing_req.await;

    let session_id = derived_session_id;
    let is_new_session = !session_store::session_dir(&session_id)?.exists();
    tracing::debug!(is_new_session, "checked Telegram session");
    if is_new_session {
        tracing::debug!("launching Telegram session");
        {
            let (at, sid, cc, ccd, coc, txt, wd) = (
                agent_type.clone(),
                session_id.clone(),
                claude_command.0.clone(),
                claude_config_dir.clone(),
                codex_command.0.clone(),
                text.clone(),
                working_dir.0.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let opts = spawn_options(&at, &cc, (*ccd).as_deref(), &coc, Some(&txt), &wd);
                session::launch_session_with_id(&sid, &opts)
            })
            .await??
        };
        tracing::debug!("Telegram session launched");
    }
    record_mapping(&session_map, &key).await;

    let already_subscribed = active_subscribers.read().await.contains_key(&session_id);
    if !already_subscribed {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let abort_handle = spawn_output_subscriber(bot, session_id.clone(), key, ready_tx);
        active_subscribers
            .write()
            .await
            .insert(session_id.clone(), abort_handle);

        if is_new_session {
            let _ = ready_rx.await;
        }
    }

    if !is_new_session {
        let fifo_path = session_store::message_send_fifo_path(&session_id)?;

        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            session_fifo::write_prompt_to_fifo(&fifo_path, &text)
                .map_err(|err| anyhow::anyhow!("{err}"))
        })
        .await??;
    }

    Ok(())
}

async fn record_mapping(map: &SessionMap, key: &ConversationKey) {
    if map.record(key.clone()).await.is_err() {
        tracing::warn!("could not persist Telegram session mapping");
    }
}

fn spawn_output_subscriber(
    bot: Bot,
    session_id: String,
    key: ConversationKey,
    ready_tx: tokio::sync::oneshot::Sender<()>,
) -> AbortHandle {
    let handle = tokio::spawn(async move {
        let recv_fifo_path = match session_store::message_receive_fifo_path(&session_id) {
            Ok(path) => path,
            Err(error) => {
                tracing::warn!(%error, "could not resolve Telegram session output path");
                let _ = ready_tx.send(());
                return;
            }
        };

        for _ in 0..60 {
            if recv_fifo_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        let stream = match tokio::time::timeout(
            Duration::from_secs(6),
            tokio::fs::OpenOptions::new()
                .read(true)
                .open(&recv_fifo_path),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                tracing::warn!(kind = ?e.kind(), "could not open Telegram session output");
                let _ = ready_tx.send(());
                return;
            }
            Err(_) => {
                tracing::warn!("timed out waiting for Telegram session output writer");
                let _ = ready_tx.send(());
                return;
            }
        };

        let _ = ready_tx.send(());

        let chat_id = ChatId(key.chat_id);
        let typing_active = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let typing_flag = typing_active.clone();
        let typing_bot = bot.clone();
        let typing_thread_id = key.thread_id;
        let typing_handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                if typing_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut req = typing_bot.send_chat_action(chat_id, ChatAction::Typing);
                    if let Some(thread_id) = typing_thread_id {
                        req = req.message_thread_id(thread_id);
                    }
                    let _ = req.await;
                }
            }
        });

        let mut lines = tokio::io::BufReader::new(stream).lines();

        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }

            let parsed: Result<session_message::SessionMessage, _> = serde_json::from_str(&line);
            let text = match parsed {
                Ok(session_message::SessionMessage::User { .. }) => {
                    typing_active.store(true, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
                Ok(session_message::SessionMessage::Assistant { message }) => {
                    typing_active.store(false, std::sync::atomic::Ordering::Relaxed);
                    let texts: Vec<&str> = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            session_message::ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if texts.is_empty() {
                        continue;
                    }
                    texts.join("\n")
                }
                _ => continue,
            };

            for chunk in format::split_for_telegram(&text) {
                let mut req = bot.send_message(chat_id, chunk);
                if let Some(thread_id) = key.thread_id {
                    req = req.message_thread_id(thread_id);
                }
                if let Err(e) = req.await {
                    tracing::warn!(
                        kind = request_error_kind(&e),
                        "could not send Telegram message"
                    );
                }
            }
        }

        typing_handle.abort();
    });
    handle.abort_handle()
}

#[cfg(test)]
mod tests {
    use super::*;
    use teloxide::types::Seconds;

    #[test]
    fn startup_retry_is_bounded_and_honors_telegram_delay() {
        let throttled = RequestError::RetryAfter(Seconds::from_seconds(12));
        assert_eq!(
            setup_retry_delay(&throttled, 0),
            Some(Duration::from_secs(12))
        );
        assert_eq!(setup_retry_delay(&throttled, 2), None);
        let too_long = RequestError::RetryAfter(Seconds::from_seconds(91));
        assert_eq!(setup_retry_delay(&too_long, 0), None);
    }

    #[tokio::test]
    async fn webhook_preflight_only_retries_retryable_errors() {
        let mut attempts = 0;
        let configured = has_webhook(|| {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(RequestError::RetryAfter(Seconds::from_seconds(0)))
            } else {
                Ok(true)
            })
        })
        .await
        .unwrap();
        assert!(configured);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn webhook_preflight_does_not_disclose_raw_responses() {
        let raw = "synthetic private response";
        let mut attempts = 0;
        let error = has_webhook(|| {
            attempts += 1;
            std::future::ready(Err(RequestError::InvalidJson {
                source: Arc::new(serde_json::from_str::<bool>(raw).unwrap_err()),
                raw: raw.into(),
            }))
        })
        .await
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(
            error.to_string(),
            "could not check Telegram webhook: invalid response"
        );
    }

    #[test]
    fn resolve_working_dir_does_not_mutate_process_cwd() {
        let before = std::env::current_dir().expect("cwd");
        let tmp = tempfile::tempdir().expect("tempdir");
        let resolved = resolve_working_dir(Some(tmp.path().to_path_buf())).expect("resolve");
        assert_eq!(resolved, tmp.path());
        assert_eq!(std::env::current_dir().expect("cwd"), before);

        let missing = tmp.path().join("does-not-exist");
        assert!(resolve_working_dir(Some(missing)).is_err());
    }
}
