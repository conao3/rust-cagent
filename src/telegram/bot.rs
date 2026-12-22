use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    store::{self as session_store, SessionInspection, SessionStatus},
};

use super::config::{self, AgentType};
use super::format;
use super::mapping::{ConversationKey, SessionMap};

static NEXT_SUBSCRIBER_GEN: AtomicU64 = AtomicU64::new(1);

type ActiveSubscribers = Arc<RwLock<HashMap<String, (u64, AbortHandle)>>>;

#[derive(Clone)]
struct ClaudeCommand(Arc<String>);

#[derive(Clone)]
struct CodexCommand(Arc<String>);

#[derive(Clone)]
struct WorkingDir(Arc<PathBuf>);

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionDispatchPlan {
    ReuseRunning,
    RespawnStale,
    LaunchNew,
}

fn plan_telegram_session(inspection: Option<&SessionInspection>) -> SessionDispatchPlan {
    match inspection {
        Some(info) if info.status == SessionStatus::Running => SessionDispatchPlan::ReuseRunning,
        Some(_) => SessionDispatchPlan::RespawnStale,
        None => SessionDispatchPlan::LaunchNew,
    }
}

fn next_subscriber_generation() -> u64 {
    NEXT_SUBSCRIBER_GEN.fetch_add(1, Ordering::Relaxed)
}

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

fn send_retry_delay(error: &RequestError, attempt: u32) -> Option<Duration> {
    if attempt >= 2 {
        return None;
    }
    match error {
        RequestError::RetryAfter(seconds) if seconds.duration() <= Duration::from_secs(30) => {
            Some(seconds.duration())
        }
        _ => None,
    }
}

async fn send_chunk_with_retry<F, Fut>(mut send: F) -> Result<(), RequestError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), RequestError>>,
{
    for attempt in 0..=2 {
        match send().await {
            Ok(()) => return Ok(()),
            Err(error) => {
                if let Some(delay) = send_retry_delay(&error, attempt) {
                    tracing::warn!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        "Telegram rate limit encountered; retrying chunk"
                    );
                    tokio::time::sleep(delay).await;
                } else {
                    return Err(error);
                }
            }
        }
    }
    unreachable!()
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
    let active_subscribers: ActiveSubscribers = Arc::new(RwLock::new(HashMap::new()));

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

async fn remove_and_abort_subscriber(active_subscribers: &ActiveSubscribers, session_id: &str) {
    if let Some((_, handle)) = active_subscribers.write().await.remove(session_id) {
        handle.abort();
    }
}

async fn register_subscriber(
    bot: Bot,
    session_id: &str,
    key: &ConversationKey,
    active_subscribers: &ActiveSubscribers,
    wait_ready: bool,
) {
    let generation = next_subscriber_generation();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let recv_fifo_path = match session_store::message_receive_fifo_path(session_id) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "could not resolve Telegram session output path");
            return;
        }
    };
    let abort_handle = spawn_output_subscriber(
        bot,
        session_id.to_string(),
        recv_fifo_path,
        key.clone(),
        generation,
        active_subscribers.clone(),
        ready_tx,
    );
    if let Some((_, previous)) = active_subscribers
        .write()
        .await
        .insert(session_id.to_string(), (generation, abort_handle))
    {
        previous.abort();
    }
    if wait_ready {
        let _ = ready_rx.await;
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
    active_subscribers: ActiveSubscribers,
) -> anyhow::Result<()> {
    let text = match msg.text() {
        Some(t) => t.to_string(),
        None => return Ok(()),
    };

    let key = ConversationKey::from_message(&msg);
    let session_id = key.session_id();
    let chat_id = ChatId(key.chat_id);
    tracing::debug!("received Telegram text message");

    if text == "/new" {
        remove_and_abort_subscriber(&active_subscribers, &session_id).await;
        {
            let (at, sid, cc, ccd, coc, wd) = (
                agent_type.clone(),
                session_id.clone(),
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
        register_subscriber(bot.clone(), &session_id, &key, &active_subscribers, true).await;

        let _ = send_chunk_with_retry(|| {
            let mut req = bot.send_message(chat_id, "Session renewed.");
            if let Some(thread_id) = key.thread_id {
                req = req.message_thread_id(thread_id);
            }
            async move { req.await.map(|_| ()) }
        })
        .await;
        return Ok(());
    }

    let mut typing_req = bot.send_chat_action(chat_id, ChatAction::Typing);
    if let Some(thread_id) = key.thread_id {
        typing_req = typing_req.message_thread_id(thread_id);
    }
    let _ = typing_req.await;

    let inspection = session_store::inspect_session(&session_id)?;
    let dispatch = plan_telegram_session(inspection.as_ref());
    tracing::debug!(?dispatch, "evaluated Telegram session state");

    let launched_fresh = match dispatch {
        SessionDispatchPlan::ReuseRunning => false,
        SessionDispatchPlan::RespawnStale => {
            tracing::info!("cleaning up stale Telegram session and respawning");
            remove_and_abort_subscriber(&active_subscribers, &session_id).await;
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
                session::respawn_session(&sid, &opts)
            })
            .await??;
            true
        }
        SessionDispatchPlan::LaunchNew => {
            tracing::debug!("launching Telegram session");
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
            .await??;
            true
        }
    };
    record_mapping(&session_map, &key).await;

    let already_subscribed = active_subscribers.read().await.contains_key(&session_id);
    if !already_subscribed {
        register_subscriber(
            bot.clone(),
            &session_id,
            &key,
            &active_subscribers,
            launched_fresh,
        )
        .await;
    }

    if !launched_fresh {
        let fifo_path = session_store::message_send_fifo_path(&session_id)?;
        let text_for_fifo = text.clone();
        let send_res = tokio::task::spawn_blocking(move || {
            session_fifo::write_prompt_to_fifo(&fifo_path, &text_for_fifo)
        })
        .await?;

        match send_res {
            Ok(()) => {}
            Err(session_fifo::SendPromptError::TargetNotRunning(_)) => {
                tracing::info!("Telegram session exited before prompt write; respawning");
                remove_and_abort_subscriber(&active_subscribers, &session_id).await;
                let (at, sid, cc, ccd, coc, txt, wd) = (
                    agent_type,
                    session_id.clone(),
                    claude_command.0,
                    claude_config_dir,
                    codex_command.0,
                    text,
                    working_dir.0,
                );
                tokio::task::spawn_blocking(move || {
                    let opts = spawn_options(&at, &cc, (*ccd).as_deref(), &coc, Some(&txt), &wd);
                    session::respawn_session(&sid, &opts)
                })
                .await??;
                register_subscriber(bot, &session_id, &key, &active_subscribers, true).await;
            }
            Err(session_fifo::SendPromptError::Other(err)) => return Err(err),
        }
    }

    Ok(())
}

async fn record_mapping(map: &SessionMap, key: &ConversationKey) {
    if map.record(key.clone()).await.is_err() {
        tracing::warn!("could not persist Telegram session mapping");
    }
}

async fn cleanup_subscriber_entry(
    active_subscribers: &ActiveSubscribers,
    session_id: &str,
    generation: u64,
) {
    let mut map = active_subscribers.write().await;
    if map
        .get(session_id)
        .is_some_and(|(gen_id, _)| *gen_id == generation)
    {
        map.remove(session_id);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_output_subscriber_with_hooks<TF, TFut, MF, MFut>(
    session_id: String,
    recv_fifo_path: PathBuf,
    generation: u64,
    active_subscribers: ActiveSubscribers,
    ready_tx: tokio::sync::oneshot::Sender<()>,
    typing_interval: Duration,
    on_typing: TF,
    mut on_chunk: MF,
) -> AbortHandle
where
    TF: Fn() -> TFut + Send + Sync + 'static,
    TFut: Future<Output = ()> + Send + 'static,
    MF: FnMut(String) -> MFut + Send + 'static,
    MFut: Future<Output = ()> + Send + 'static,
{
    let handle = tokio::spawn(async move {
        for _ in 0..60 {
            if recv_fifo_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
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
                cleanup_subscriber_entry(&active_subscribers, &session_id, generation).await;
                return;
            }
            Err(_) => {
                tracing::warn!("timed out waiting for Telegram session output writer");
                let _ = ready_tx.send(());
                cleanup_subscriber_entry(&active_subscribers, &session_id, generation).await;
                return;
            }
        };

        let _ = ready_tx.send(());

        let typing_active = Arc::new(AtomicBool::new(false));
        let typing_flag = typing_active.clone();
        let typing_handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(typing_interval).await;
                if typing_flag.load(Ordering::Relaxed) {
                    on_typing().await;
                }
            }
        });
        // RAII drop guard guarantees `typing_handle` is aborted even when this outer
        // subscriber task is cancelled via `AbortHandle::abort()`.
        let _typing_guard = AbortOnDrop(typing_handle.abort_handle());

        let mut lines = tokio::io::BufReader::new(stream).lines();

        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }

            let parsed: Result<session_message::SessionMessage, _> = serde_json::from_str(&line);
            let text = match parsed {
                Ok(session_message::SessionMessage::User { .. }) => {
                    typing_active.store(true, Ordering::Relaxed);
                    continue;
                }
                Ok(session_message::SessionMessage::Assistant { message }) => {
                    typing_active.store(false, Ordering::Relaxed);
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

            for chunk in format::non_blank_chunks(&text) {
                on_chunk(chunk.to_string()).await;
            }
        }

        cleanup_subscriber_entry(&active_subscribers, &session_id, generation).await;
    });
    handle.abort_handle()
}

fn spawn_output_subscriber(
    bot: Bot,
    session_id: String,
    recv_fifo_path: PathBuf,
    key: ConversationKey,
    generation: u64,
    active_subscribers: ActiveSubscribers,
    ready_tx: tokio::sync::oneshot::Sender<()>,
) -> AbortHandle {
    let chat_id = ChatId(key.chat_id);
    let thread_id = key.thread_id;
    let typing_bot = bot.clone();
    let msg_bot = bot;

    spawn_output_subscriber_with_hooks(
        session_id,
        recv_fifo_path,
        generation,
        active_subscribers,
        ready_tx,
        Duration::from_secs(4),
        move || {
            let bot = typing_bot.clone();
            async move {
                let mut req = bot.send_chat_action(chat_id, ChatAction::Typing);
                if let Some(tid) = thread_id {
                    req = req.message_thread_id(tid);
                }
                let _ = req.await;
            }
        },
        move |chunk: String| {
            let bot = msg_bot.clone();
            async move {
                if let Err(e) = send_chunk_with_retry(|| {
                    let mut req = bot.send_message(chat_id, chunk.clone());
                    if let Some(tid) = thread_id {
                        req = req.message_thread_id(tid);
                    }
                    async move { req.await.map(|_| ()) }
                })
                .await
                {
                    tracing::warn!(
                        kind = request_error_kind(&e),
                        "could not send Telegram message"
                    );
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::AtomicUsize;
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

    #[test]
    fn stale_and_corrupt_sessions_trigger_respawn_while_running_is_reused() {
        assert_eq!(plan_telegram_session(None), SessionDispatchPlan::LaunchNew);
        for (status, expected) in [
            (SessionStatus::Running, SessionDispatchPlan::ReuseRunning),
            (SessionStatus::Stale, SessionDispatchPlan::RespawnStale),
            (
                SessionStatus::MissingMetadata,
                SessionDispatchPlan::RespawnStale,
            ),
            (
                SessionStatus::InvalidMetadata,
                SessionDispatchPlan::RespawnStale,
            ),
        ] {
            let inspection = SessionInspection {
                session_id: "-42:0".to_string(),
                status,
                pid: Some(1234),
                cwd: Some("/tmp".to_string()),
            };
            assert_eq!(plan_telegram_session(Some(&inspection)), expected);
        }
    }

    #[tokio::test]
    async fn send_chunk_with_retry_retries_bounded_retry_after() {
        let mut attempts = 0usize;
        send_chunk_with_retry(|| {
            attempts += 1;
            std::future::ready(if attempts <= 2 {
                Err(RequestError::RetryAfter(Seconds::from_seconds(0)))
            } else {
                Ok(())
            })
        })
        .await
        .expect("third attempt must succeed");
        assert_eq!(attempts, 3);

        let mut over_budget_attempts = 0usize;
        let err = send_chunk_with_retry(|| {
            over_budget_attempts += 1;
            std::future::ready(Err(RequestError::RetryAfter(Seconds::from_seconds(45))))
        })
        .await
        .expect_err("must not wait > 30s");
        assert!(matches!(err, RequestError::RetryAfter(_)));
        assert_eq!(over_budget_attempts, 1);
    }

    #[tokio::test]
    async fn aborting_subscriber_stops_typing_handle_immediately() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        session_store::create_session_dir_at(&root, "abort-test").unwrap();
        let recv_fifo = session_store::message_receive_fifo_path_at(&root, "abort-test");

        let mut writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&recv_fifo)
            .unwrap();

        let active: ActiveSubscribers = Arc::new(RwLock::new(HashMap::new()));
        let typing_ticks = Arc::new(AtomicUsize::new(0));
        let ticks_clone = typing_ticks.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

        let abort_handle = spawn_output_subscriber_with_hooks(
            "abort-test".to_string(),
            recv_fifo,
            1,
            active.clone(),
            ready_tx,
            Duration::from_millis(15),
            move || {
                let c = ticks_clone.clone();
                async move {
                    c.fetch_add(1, Ordering::Relaxed);
                }
            },
            |_chunk| async {},
        );
        ready_rx.await.unwrap();

        // Activate typing by sending a User message.
        use std::io::Write;
        writeln!(
            writer,
            "{{\"type\":\"user\",\"message\":{{\"content\":[]}}}}"
        )
        .unwrap();

        // Wait until at least 2 typing ticks fire.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while typing_ticks.load(Ordering::Relaxed) < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(typing_ticks.load(Ordering::Relaxed) >= 2);

        // Abort outer subscriber; RAII guard must immediately abort the inner typing loop.
        abort_handle.abort();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let snapshot = typing_ticks.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            typing_ticks.load(Ordering::Relaxed),
            snapshot,
            "typing task must stop ticking immediately after outer abort"
        );
    }

    #[tokio::test]
    async fn subscriber_removes_itself_from_active_map_and_skips_blank_chunks_on_eof() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sessions");
        session_store::create_session_dir_at(&root, "eof-test").unwrap();
        let recv_fifo = session_store::message_receive_fifo_path_at(&root, "eof-test");

        let mut writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&recv_fifo)
            .unwrap();

        let active: ActiveSubscribers = Arc::new(RwLock::new(HashMap::new()));
        let delivered = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let delivered_clone = delivered.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

        let abort_handle = spawn_output_subscriber_with_hooks(
            "eof-test".to_string(),
            recv_fifo,
            7,
            active.clone(),
            ready_tx,
            Duration::from_secs(60),
            || async {},
            move |chunk| {
                let d = delivered_clone.clone();
                async move {
                    d.lock().await.push(chunk);
                }
            },
        );
        active
            .write()
            .await
            .insert("eof-test".to_string(), (7, abort_handle));
        ready_rx.await.unwrap();

        use std::io::Write;
        // Emit one whitespace-only assistant message (must be skipped) and one real message.
        writeln!(
            writer,
            "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"   \\n\\n  \"}}]}}}}"
        )
        .unwrap();
        writeln!(
            writer,
            "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"hello telegram\"}}]}}}}"
        )
        .unwrap();

        // Drop writer to close sole write end and trigger EOF.
        drop(writer);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while active.read().await.contains_key("eof-test") && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !active.read().await.contains_key("eof-test"),
            "subscriber must remove its active_subscribers entry on FIFO EOF"
        );
        assert_eq!(*delivered.lock().await, vec!["hello telegram".to_string()]);
    }
}
